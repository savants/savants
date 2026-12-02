//! Cross-encoder reranking using fastembed (ONNX-based, local).
//!
//! Two-stage retrieval: fused_search's existing heuristics (embedding cosine
//! similarity, name/body matching, graph centrality, recency) produce a cheap
//! first-pass candidate list; this reranks the top few of those candidates by
//! scoring (query, candidate) pairs jointly, which catches relevance signals
//! a pooled single-vector query embedding can miss on compound/multi-term
//! queries -- the dominant remaining source of search noise on long
//! technical queries (see fusion_query.rs's name-match rescue-clause fix,
//! which addressed a narrower, separate cause of the same symptom).
//!
//! Same model family as embeddings.rs' JinaEmbeddingsV2BaseCode for
//! consistency; fastembed has no code-specific reranker option, so
//! JINARerankerV1TurboEn (small/fast) is the closest fit.

#[cfg(feature = "embeddings")]
use fastembed::{TextRerank, RerankInitOptions, RerankerModel};

pub struct Reranker {
    #[cfg(feature = "embeddings")]
    model: TextRerank,
}

impl Reranker {
    /// Create a new reranker. Downloads model on first use (~150MB).
    pub fn new() -> Result<Self, String> {
        #[cfg(feature = "embeddings")]
        {
            let model = TextRerank::try_new(
                RerankInitOptions::new(RerankerModel::JINARerankerV1TurboEn).with_show_download_progress(true)
            ).map_err(|e| format!("Failed to load reranker model: {}", e))?;
            Ok(Self { model })
        }

        #[cfg(not(feature = "embeddings"))]
        {
            Ok(Self {})
        }
    }

    /// Rerank `documents` against `query`. Returns (original_index, score)
    /// pairs, NOT necessarily in original order (fastembed sorts by score
    /// descending) -- callers should index back into their own candidate
    /// list by the returned index rather than assume positional alignment.
    pub fn rerank(&mut self, query: &str, documents: &[String]) -> Result<Vec<(usize, f32)>, String> {
        #[cfg(feature = "embeddings")]
        {
            // fastembed's rerank() requires query and documents to share the
            // same AsRef<str> type parameter -- query is &str, so documents
            // needs to be &[&str], not &[String] (String doesn't implement
            // AsRef<[&str]>).
            let doc_refs: Vec<&str> = documents.iter().map(|s| s.as_str()).collect();
            let results = self.model.rerank(query, doc_refs.as_slice(), false, None)
                .map_err(|e| format!("Reranking failed: {}", e))?;
            Ok(results.into_iter().map(|r| (r.index, r.score)).collect())
        }

        #[cfg(not(feature = "embeddings"))]
        {
            // No reranker available without the embeddings feature -- return
            // a neutral, order-preserving no-op so callers degrade to their
            // existing first-pass ranking rather than erroring out.
            let _ = query;
            Ok(documents.iter().enumerate().map(|(i, _)| (i, 0.5)).collect())
        }
    }
}
