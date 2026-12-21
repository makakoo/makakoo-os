//! Non-blocking startup probe and model-checked vector search for
//! `SuperbrainStore`.

use std::sync::Arc;

use crate::embeddings::EmbeddingClient;
use crate::error::Result;

use super::folder_index::model_meta::{IndexModelState, SHORT_BULK_MISMATCH_REASON};
use super::store::{SuperbrainStore, VectorHit};
use super::vector_model::BrainVectorStatus;
use super::vector_rebuild::BrainRebuildCoordinator;

/// Check stored Brain aliases on open and spawn a non-blocking endpoint probe
/// when existing vectors are present inside a Tokio runtime.
pub fn check_and_probe_brain_on_open(
    store: Arc<SuperbrainStore>,
    short_emb: Option<Arc<EmbeddingClient>>,
    bulk_emb: Arc<EmbeddingClient>,
    coordinator: Arc<BrainRebuildCoordinator>,
) {
    let short_alias = short_emb.as_deref().map(EmbeddingClient::model);
    let _ = store.check_brain_alias_on_open(bulk_emb.model(), short_alias);
    if tokio::runtime::Handle::try_current().is_ok()
        && store.stats().map(|s| s.vector_count > 0).unwrap_or(false)
    {
        let probe_guard = coordinator.enter_probe();
        tokio::spawn(async move {
            let _probe = probe_guard;
            probe_and_reconcile_brain(store, short_emb, bulk_emb, coordinator).await;
        });
    }
}

/// Non-blocking startup probe for `brain_vectors`. Unreachable endpoints leave
/// the current state untouched.
pub async fn probe_and_reconcile_brain(
    store: Arc<SuperbrainStore>,
    short_emb: Option<Arc<EmbeddingClient>>,
    bulk_emb: Arc<EmbeddingClient>,
    coordinator: Arc<BrainRebuildCoordinator>,
) {
    let Ok(stats) = store.stats() else {
        return;
    };
    if stats.vector_count == 0 || coordinator.is_active(store.path()) {
        return;
    }
    let Ok((bulk_model, bulk_dim)) = bulk_emb.probe_model().await else {
        return;
    };

    let short_result = match short_emb.as_ref() {
        Some(s) if s.model() != bulk_emb.model() || s.base_url() != bulk_emb.base_url() => {
            s.probe_model().await.ok()
        }
        Some(_) => Some((bulk_model.clone(), bulk_dim)),
        None => None,
    };

    if let Some((ref short_model, short_dim)) = short_result {
        if short_model != &bulk_model || short_dim != bulk_dim {
            let _ = store.mark_vectors_stale_unless_rebuilding(SHORT_BULK_MISMATCH_REASON);
            return;
        }
    }

    let Ok(status) = store.vector_status() else {
        return;
    };
    let matches_stored =
        status.embed_model.as_deref() == Some(&bulk_model) && status.embed_dim == Some(bulk_dim);

    if matches_stored {
        if status.index_state == IndexModelState::Stale
            && matches!(
                status.stale_reason.as_deref(),
                Some(
                    "embed_alias_changed"
                        | "short_embed_alias_changed"
                        | SHORT_BULK_MISMATCH_REASON
                )
            )
        {
            let _ = store.set_vectors_ready_if_stale_for(
                &[
                    "embed_alias_changed",
                    "short_embed_alias_changed",
                    SHORT_BULK_MISMATCH_REASON,
                ],
                &bulk_model,
                bulk_dim,
                bulk_emb.model(),
                short_emb.as_deref().map(EmbeddingClient::model),
            );
            return;
        }
        if status.index_state == IndexModelState::Stale {
            coordinator
                .spawn_rebuild(store, bulk_emb, short_emb, short_result)
                .await;
        }
        return;
    }

    // A rebuild that started after the is_active check owns the state.
    if !matches!(
        store.mark_vectors_stale_unless_rebuilding("model_changed_on_probe"),
        Ok(true)
    ) {
        return;
    }
    coordinator
        .spawn_rebuild(store, bulk_emb, short_emb, short_result)
        .await;
}

/// Model-checked vector search over `SuperbrainStore`. Returns empty vector
/// hits while stale or rebuilding (and triggers background rebuild).
pub async fn search_brain_vectors_checked(
    store: &Arc<SuperbrainStore>,
    short_emb: &Arc<EmbeddingClient>,
    bulk_emb: Option<&Arc<EmbeddingClient>>,
    coordinator: &Arc<BrainRebuildCoordinator>,
    query: &str,
    limit: usize,
) -> Result<Vec<VectorHit>> {
    let status = store.vector_status()?;
    let vector_count = store.stats()?.vector_count;
    if vector_count == 0 {
        return Ok(Vec::new());
    }

    if status.index_state != IndexModelState::Ready {
        maybe_trigger_brain_rebuild(store, &status, Some(short_emb), bulk_emb, coordinator, None)
            .await;
        return Ok(Vec::new());
    }

    let res = short_emb.embed_with_meta(query).await?;
    let model_mismatch = status.embed_model.as_deref() != Some(res.model.as_str());
    let dim_mismatch = status.embed_dim != Some(res.dim);
    if model_mismatch || dim_mismatch {
        let reason = if model_mismatch {
            format!(
                "model_mismatch: index={:?} query={}",
                status.embed_model, res.model
            )
        } else {
            format!(
                "dim_mismatch: index={:?} query={}",
                status.embed_dim, res.dim
            )
        };
        // A running rebuild owns the state: answer from FTS until it lands.
        if !store.mark_vectors_stale_unless_rebuilding(&reason)? {
            return Ok(Vec::new());
        }
        let fresh_status = store.vector_status()?;
        maybe_trigger_brain_rebuild(
            store,
            &fresh_status,
            Some(short_emb),
            bulk_emb,
            coordinator,
            Some((res.model, res.dim)),
        )
        .await;
        return Ok(Vec::new());
    }

    store.vector_search_for_model(&res.vector, &res.model, limit)
}

async fn maybe_trigger_brain_rebuild(
    store: &Arc<SuperbrainStore>,
    status: &BrainVectorStatus,
    short_emb: Option<&Arc<EmbeddingClient>>,
    bulk_emb: Option<&Arc<EmbeddingClient>>,
    coordinator: &Arc<BrainRebuildCoordinator>,
    observed_short: Option<(String, usize)>,
) {
    let Some(b_emb) = bulk_emb.or(short_emb) else {
        return;
    };
    if coordinator.is_active(store.path()) {
        return;
    }
    if status.stale_reason.as_deref() == Some(SHORT_BULK_MISMATCH_REASON) {
        let Ok(b_pair) = b_emb.probe_model().await else {
            return;
        };
        match short_emb {
            Some(s_emb) => match s_emb.probe_model().await {
                Ok(s_pair) if s_pair == b_pair => {}
                _ => return,
            },
            None => return,
        }
    }
    coordinator
        .spawn_rebuild(
            Arc::clone(store),
            Arc::clone(b_emb),
            short_emb.cloned(),
            observed_short,
        )
        .await;
}

/// Resolve checked vector hits to the same source-aware records as FTS.
pub async fn search_semantic_hits(
    store: &Arc<SuperbrainStore>,
    short: &Arc<EmbeddingClient>,
    bulk: Option<&Arc<EmbeddingClient>>,
    coordinator: &Arc<BrainRebuildCoordinator>,
    query: &str,
    limit: usize,
) -> Result<Vec<super::store::SearchHit>> {
    let vectors =
        search_brain_vectors_checked(store, short, bulk, coordinator, query, limit).await?;
    let mut hits = Vec::with_capacity(vectors.len());
    for hit in vectors {
        if let Some(doc) = store.get_document(&hit.doc_id)? {
            hits.push(super::store::SearchHit {
                doc_id: doc.doc_id,
                content: doc.content,
                doc_type: doc.doc_type,
                score: hit.similarity,
                metadata: doc.metadata,
                source_name: doc.source_name,
                source_type: doc.source_type,
                source_role: doc.source_role,
                relative_path: doc.relative_path,
            });
        }
    }
    Ok(hits)
}

/// Interleave ranks, not raw BM25 and cosine scores. A missing, stale or
/// temporarily unavailable vector index must not hide a keyword result.
pub async fn search_brain_hybrid(
    store: &Arc<SuperbrainStore>,
    short: Option<&Arc<EmbeddingClient>>,
    bulk: Option<&Arc<EmbeddingClient>>,
    coordinator: &Arc<BrainRebuildCoordinator>,
    query: &str,
    limit: usize,
) -> Result<Vec<super::store::SearchHit>> {
    let keywords = store.search(query, limit)?;
    let Some(short) = short.filter(|_| limit > 0) else {
        return Ok(keywords);
    };
    let semantic = match search_semantic_hits(store, short, bulk, coordinator, query, limit).await {
        Ok(v) if !v.is_empty() => v,
        Ok(_) => return Ok(keywords),
        Err(error) => {
            tracing::warn!(%error, "vector search failed; using keyword results");
            return Ok(keywords);
        }
    };
    let mut seen = std::collections::HashSet::new();
    let mut hits = Vec::new();
    let mut left = keywords.into_iter();
    let mut right = semantic.into_iter();
    while hits.len() < limit {
        let pair = [left.next(), right.next()];
        if pair.iter().all(Option::is_none) {
            break;
        }
        for hit in pair.into_iter().flatten() {
            if hits.len() < limit && seen.insert(hit.doc_id.clone()) {
                hits.push(hit);
            }
        }
    }
    Ok(hits)
}
