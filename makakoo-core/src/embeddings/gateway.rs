//! OpenAI-compatible embedding transport. E5 prefixes are local-only.

use std::time::Duration;

use serde_json::{json, Value};

use super::{
    response, EmbedBatchResult, Embedder, Gateway, InputKind, MakakooError, Result,
    DEFAULT_EMBED_TIMEOUT,
};

impl Gateway {
    fn http_client(&self) -> Result<&reqwest::Client> {
        self.client.get_or_try_init(|| {
            reqwest::Client::builder()
                .timeout(DEFAULT_EMBED_TIMEOUT)
                .build()
                .map_err(|e| MakakooError::llm(format!("embedding http client init failed: {e}")))
        })
    }
}

impl Embedder for Gateway {
    async fn embed_chunk(
        &self,
        texts: &[&str],
        _kind: InputKind,
        timeout: Option<Duration>,
    ) -> Result<EmbedBatchResult> {
        let url = format!("{}/embeddings", self.base_url);
        let body = json!({
            "model": self.model,
            "input": texts,
        });
        let mut req = self.http_client()?.post(&url).json(&body);
        if let Some(t) = timeout {
            req = req.timeout(t);
        }
        if let Some(k) = &self.api_key {
            req = req.header("Authorization", format!("Bearer {k}"));
        }
        let resp = req.send().await?;
        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            return Err(MakakooError::llm(format!("http {status}: {text}")));
        }
        let v: Value = resp.json().await?;
        let reported_model = v
            .get("model")
            .and_then(|m| m.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| self.model.clone());
        let data = v
            .get("data")
            .and_then(|d| d.as_array())
            .ok_or_else(|| MakakooError::llm("no data array in embeddings response"))?;
        let out = response::order_embedding_items(data)?;
        let dim = out.first().map(|vec| vec.len()).unwrap_or(0);
        if out.iter().any(|vec| vec.len() != dim) {
            return Err(MakakooError::llm(
                "inconsistent embedding dimensions in batch response",
            ));
        }
        Ok(EmbedBatchResult {
            vectors: out,
            model: reported_model,
            dim,
        })
    }
}
