//! `makakoo search` — full-text search by default; opt in to meaning search.

use crate::context::CliContext;
use crate::output;

pub fn keyword(ctx: &CliContext, query: &str, limit: usize) -> anyhow::Result<i32> {
    let hits = ctx.store()?.search(query, limit)?;
    output::print_search_hits(&hits);
    Ok(0)
}

pub async fn run(
    ctx: &CliContext,
    query: &str,
    limit: usize,
    semantic: bool,
) -> anyhow::Result<i32> {
    if !semantic {
        return keyword(ctx, query, limit);
    }
    let store = ctx.store()?;
    let hits = makakoo_core::superbrain::vector_model::search_semantic_hits(
        &store,
        &ctx.embeddings(),
        Some(&ctx.bulk_embeddings()),
        &ctx.brain_rebuild(),
        query,
        limit,
    )
    .await?;
    output::print_search_hits(&hits);
    Ok(0)
}
