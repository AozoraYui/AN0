pub mod chunker;
pub mod embedder;
pub mod engine;
pub mod store;

pub use chunker::{
    VECTOR_DOC_MAX_CHARS, VECTOR_TEXT_CHUNK_CHARS, VECTOR_TEXT_CHUNK_OVERLAP, VectorDocument,
    VectorSource, build_checkpoint_row_vector_docs, build_doc_id, build_group_message_vector_docs,
    build_history_row_vector_docs, build_summary_row_vector_docs, build_user_profile_vector_docs,
    is_worth_indexing, normalize_vector_text, split_text_chunks,
};
pub use embedder::{
    DeterministicHashEmbedder, Embedder, EmbedderKind, LocalOnnxEmbedder, RemoteApiEmbedder,
    build_embedder_from_config, l2_normalize_in_place,
};
pub use engine::{
    AUTO_CONTEXT_MAX_CHARS, AUTO_CONTEXT_TOP_K, MEMORY_SEARCH_TOOL_MAX_CHARS, MemorySearchArgs,
    MemorySearchOutcome, MemorySearchScope, MigrationOptions, MigrationOutcome,
    MigrationProgressSummary, SemanticContextResult, VECTOR_INDEX_SCHEMA_VERSION,
    VECTOR_MIGRATION_BATCH_SIZE, VectorIndexState, VectorMemoryEngine, VectorMemoryStatus,
    canonical_memory_source, format_semantic_memory_context, fuse_vector_and_fts_rrf,
    resolve_fts_user_filter, resolve_memory_search_scope,
};
pub use store::{
    SearchHit, SearchPermissionFilter, VectorDeleteFilter, VectorError, VectorStore,
    VectorStoreMeta, can_read_hit, cosine_similarity_f32,
};
