//! CPU inference. This module is compiled only for the supported release targets.

use std::{path::Path, sync::Mutex, time::Instant};

use once_cell::sync::OnceCell;
use ort::{session::Session, value::Tensor};
use tokenizers::{Tokenizer, TruncationParams};

use super::{
    install::{self, DIM},
    local::pool,
};
use crate::error::{MakakooError, Result};

pub(super) const SUPPORTED: bool = true;

// Both client roles and concurrent MCP callers share one session. Initialization
// and inference run on the blocking pool, not on the async request executor.
// Cache load failures too: retrying a document must not rehash the bundle.
static ENGINE: OnceCell<Result<Mutex<Engine>>> = OnceCell::new();

pub(super) fn embed(dir: &Path, inputs: &[String]) -> Result<Vec<Vec<f32>>> {
    let engine = ENGINE
        .get_or_init(|| {
            let start = Instant::now();
            let engine = Engine::load(dir)?;
            tracing::debug!(
                elapsed_us = start.elapsed().as_micros(),
                "local model loaded"
            );
            Ok(Mutex::new(engine))
        })
        .as_ref()
        .map_err(|e| match e {
            MakakooError::Llm(msg) => MakakooError::llm(msg.clone()),
            other => MakakooError::llm(other.to_string()),
        })?;
    let mut engine = engine.lock().map_err(failure)?;
    let start = Instant::now();
    let vectors = inputs
        .iter()
        .map(|text| engine.encode(text))
        .collect::<Result<_>>()?;
    tracing::debug!(
        inputs = inputs.len(),
        elapsed_us = start.elapsed().as_micros(),
        "local embedding batch"
    );
    Ok(vectors)
}

fn failure(e: impl std::fmt::Display) -> MakakooError {
    MakakooError::llm(format!("local embedding inference failed: {e}"))
}

struct Engine {
    session: Session,
    tokenizer: Tokenizer,
}

impl Engine {
    fn load(dir: &Path) -> Result<Self> {
        install::verify(dir)?;
        let session = Session::builder()
            .map_err(failure)?
            .with_intra_threads(2)
            .map_err(failure)?
            .commit_from_file(dir.join("model.onnx"))
            .map_err(failure)?;
        let mut tokenizer = Tokenizer::from_file(dir.join("tokenizer.json")).map_err(failure)?;
        tokenizer.with_padding(None);
        tokenizer
            .with_truncation(Some(TruncationParams {
                max_length: 512,
                ..Default::default()
            }))
            .map_err(failure)?;
        Ok(Self { session, tokenizer })
    }

    fn encode(&mut self, text: &str) -> Result<Vec<f32>> {
        let enc = self.tokenizer.encode(text, true).map_err(failure)?;
        let len = enc.len();
        let tensor = |data: &[u32]| {
            Tensor::from_array((
                [1usize, len],
                data.iter().copied().map(i64::from).collect::<Vec<_>>(),
            ))
            .map_err(failure)
        };
        let mut inputs = ort::inputs! {
            "input_ids" => tensor(enc.get_ids())?,
            "attention_mask" => tensor(enc.get_attention_mask())?,
        };
        if self
            .session
            .inputs
            .iter()
            .any(|i| i.name == "token_type_ids")
        {
            inputs.push(("token_type_ids".into(), tensor(enc.get_type_ids())?.into()));
        }
        let outputs = self.session.run(inputs).map_err(failure)?;
        let hidden = outputs
            .get("last_hidden_state")
            .ok_or_else(|| failure("missing last_hidden_state"))?;
        let (shape, values) = hidden.try_extract_tensor::<f32>().map_err(failure)?;
        if **shape != [1, len as i64, DIM as i64] {
            return Err(failure("unexpected hidden state dimensions"));
        }
        pool(values, enc.get_attention_mask(), DIM)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires makakoo embed install; run separately with --ignored --nocapture"]
    fn real_model() {
        let dir = install::directory(&crate::platform::makakoo_home());
        assert!(install::present(&dir), "run makakoo embed install first");
        let start = Instant::now();
        let mut engine = Engine::load(&dir).unwrap();
        let cold = start.elapsed();
        let query = engine
            .encode("query: Where is the railway station?")
            .unwrap();
        let start = Instant::now();
        let mut scores = Vec::new();
        const DOCS: u32 = 200;
        for text in [
            "Der Bahnhof ist im Stadtzentrum.",
            "The cat is sleeping on the sofa.",
        ]
        .iter()
        .cycle()
        .take(DOCS as usize)
        {
            let v = engine.encode(&format!("passage: {text}")).unwrap();
            assert_eq!(v.len(), DIM);
            assert!((v.iter().map(|x| x * x).sum::<f32>() - 1.).abs() < 1e-4);
            scores.push(v.iter().zip(&query).map(|(a, b)| a * b).sum::<f32>());
        }
        eprintln!(
            "cold load: {cold:?}, warm per document ({DOCS} docs): {:?}",
            start.elapsed() / DOCS
        );
        assert!(scores[0] > scores[1]);
    }
}
