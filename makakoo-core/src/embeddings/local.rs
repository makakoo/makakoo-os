use std::path::PathBuf;
use std::time::Duration;

use super::{install, EmbedBatchResult, Embedder};
use crate::error::{MakakooError, Result};

#[derive(Debug, Clone, Copy)]
pub(super) enum InputKind {
    Query,
    Passage,
}

impl InputKind {
    pub(super) fn prefixed(self, text: &str) -> String {
        match self {
            Self::Query => format!("query: {text}"),
            Self::Passage => format!("passage: {text}"),
        }
    }
}

#[derive(Debug, Clone)]
pub(super) struct Local(pub PathBuf);

impl Embedder for Local {
    async fn embed_chunk(
        &self,
        texts: &[&str],
        kind: InputKind,
        _timeout: Option<Duration>,
    ) -> Result<EmbedBatchResult> {
        let dir = self.0.clone();
        let inputs: Vec<_> = texts.iter().map(|text| kind.prefixed(text)).collect();
        let vectors = tokio::task::spawn_blocking(move || super::inference::embed(&dir, &inputs))
            .await
            .map_err(|e| MakakooError::llm(format!("local embedding inference failed: {e}")))??;
        Ok(EmbedBatchResult {
            vectors,
            model: install::MODEL.to_string(),
            dim: install::DIM,
        })
    }
}

/// Mask padding before the mean. Padded activations need not be finite.
#[cfg(any(test, feature = "local-embeddings"))]
pub(super) fn pool(hidden: &[f32], mask: &[u32], dim: usize) -> Result<Vec<f32>> {
    if dim == 0 || hidden.len() != mask.len() * dim {
        return Err(MakakooError::llm(
            "local embedding inference failed: invalid tensor shape",
        ));
    }
    let mut mean = vec![0.0; dim];
    let mut count = 0;
    for (row, &active) in hidden.chunks_exact(dim).zip(mask) {
        if active != 0 {
            count += 1;
            for (sum, x) in mean.iter_mut().zip(row) {
                *sum += x;
            }
        }
    }
    for x in &mut mean {
        *x /= count.max(1) as f32;
    }
    let norm = mean.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm == 0.0 || !norm.is_finite() {
        return Err(MakakooError::llm(
            "local embedding inference failed: invalid vector norm",
        ));
    }
    for x in &mut mean {
        *x /= norm;
    }
    Ok(mean)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefixes_preserve_unicode() {
        assert_eq!(InputKind::Query.prefixed("駅"), "query: 駅");
        assert_eq!(InputKind::Passage.prefixed("Łódź"), "passage: Łódź");
    }

    #[test]
    fn masked_mean_is_l2_normalized() {
        let v = pool(&[6., 0., f32::NAN, 9., 0., 8.], &[1, 0, 1], 2).unwrap();
        assert_eq!(v, vec![0.6, 0.8]);
        assert!(pool(&[1., 2.], &[0], 2).is_err());
        assert!(pool(&[0., 0.], &[1], 2).is_err());
        assert!(pool(&[1.], &[1], 2).is_err());
    }
}
