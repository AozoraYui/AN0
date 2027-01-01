use std::collections::HashMap;
use std::env;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use an0_config::{
    EmbeddingConfig, EmbeddingProviderKind, LocalOnnxEmbeddingConfig, RemoteApiEmbeddingConfig,
};
use an0_observability::sanitize_log_text;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use sha1::{Digest, Sha1};
use tokenizers::{EncodeOptions, Tokenizer};
use tokio::sync::Semaphore;
use tract_onnx::prelude::*;

use crate::store::VectorError;

pub type EmbedderKind = EmbeddingProviderKind;

pub fn l2_normalize_in_place(vec: &mut [f32]) {
    let norm_sq: f32 = vec.iter().map(|&v| v * v).sum();
    if norm_sq > 1e-24 {
        let inv = 1.0 / norm_sq.sqrt();
        for v in vec.iter_mut() {
            *v *= inv;
        }
    }
}

#[async_trait]
pub trait Embedder: Send + Sync {
    fn provider_kind(&self) -> EmbedderKind;
    fn model_name(&self) -> &str;
    /// Known output dimension (`None` only before first auto-locked `RemoteApi` response).
    fn dimension(&self) -> Option<usize>;
    async fn embed_batch(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, VectorError>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PoolingStrategy {
    Mean,
    Cls,
}

impl PoolingStrategy {
    fn parse(raw: &str) -> Self {
        if raw.trim().eq_ignore_ascii_case("cls") {
            Self::Cls
        } else {
            Self::Mean
        }
    }
}

type CompiledPlan = TypedRunnableModel;
type PlanCache = Mutex<HashMap<(usize, usize), Arc<CompiledPlan>>>;

struct OnnxRuntimeInner {
    tokenizer: Tokenizer,
    base_model: InferenceModel,
    num_inputs: usize,
    plans: PlanCache,
    pooling: PoolingStrategy,
    normalize: bool,
    max_seq_len: usize,
}

impl OnnxRuntimeInner {
    fn bucket_seq_len(&self, raw_len: usize) -> usize {
        let clamped = raw_len.clamp(1, self.max_seq_len);
        // Keep bucket cardinality small (e.g. only 32 & 128 for default max_seq_len=128)
        // so resident batch=1 compiled plans stay compact (~2 plans max instead of 48).
        for &bucket in &[32usize, 128, 256, 512] {
            if clamped <= bucket {
                return bucket.min(self.max_seq_len);
            }
        }
        self.max_seq_len
    }

    fn compile_plan(&self, batch: usize, seq_len: usize) -> Result<Arc<CompiledPlan>, VectorError> {
        let mut model = self.base_model.clone();
        for idx in 0..self.num_inputs {
            model
                .set_input_fact(
                    idx,
                    InferenceFact::dt_shape(i64::datum_type(), tvec![batch, seq_len]),
                )
                .map_err(|e| VectorError::Embedding(format!("ONNX input fact error: {e}")))?;
        }
        model
            .into_optimized()
            .and_then(|m| m.into_runnable())
            .map_err(|e| VectorError::Embedding(format!("ONNX compile error: {e}")))
    }

    fn plan_for(
        &self,
        batch: usize,
        seq_len: usize,
        ephemeral_cache: Option<&PlanCache>,
    ) -> Result<Arc<CompiledPlan>, VectorError> {
        // Only cache batch=1 plans persistently (used by online single-query retrieval).
        // Multi-batch plans (backfill/indexing) live in a call-scoped ephemeral cache and are
        // immediately freed once embed_batch finishes, avoiding multi-GB resident weight copies.
        if batch == 1 {
            {
                let guard = self.plans.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(plan) = guard.get(&(1, seq_len)) {
                    return Ok(Arc::clone(plan));
                }
            }
            let arc_plan = self.compile_plan(1, seq_len)?;
            let mut guard = self.plans.lock().unwrap_or_else(|e| e.into_inner());
            if guard.len() >= 4 {
                guard.clear();
            }
            guard.insert((1, seq_len), Arc::clone(&arc_plan));
            return Ok(arc_plan);
        }

        if let Some(cache) = ephemeral_cache {
            {
                let guard = cache.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(plan) = guard.get(&(batch, seq_len)) {
                    return Ok(Arc::clone(plan));
                }
            }
            let arc_plan = self.compile_plan(batch, seq_len)?;
            let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
            guard.insert((batch, seq_len), Arc::clone(&arc_plan));
            return Ok(arc_plan);
        }

        self.compile_plan(batch, seq_len)
    }

    fn run_batch(
        &self,
        texts: &[String],
        ephemeral_cache: Option<&PlanCache>,
    ) -> Result<Vec<Vec<f32>>, VectorError> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        let mut encodings = Vec::with_capacity(texts.len());
        let mut max_tokens = 1usize;
        let enc_opts = EncodeOptions::default();
        for t in texts {
            let mut batch_enc = self
                .tokenizer
                .encode(t.as_str(), &enc_opts)
                .wait()
                .map_err(|e| VectorError::Embedding(format!("tokenizer encode failed: {e}")))?;
            let enc = batch_enc
                .pop()
                .ok_or_else(|| VectorError::Embedding("tokenizer returned empty output".into()))?;
            let ids: Vec<i64> = enc.ids().iter().map(|&v| i64::from(v)).collect();
            let n = ids.len();
            let mask: Vec<i64> = (0..n)
                .map(|i| i64::from(enc.attention_mask().and_then(|m| m.get(i).copied()).unwrap_or(1)))
                .collect();
            let types: Vec<i64> = (0..n)
                .map(|i| i64::from(enc.type_ids().and_then(|t| t.get(i).copied()).unwrap_or(0)))
                .collect();
            let (ids, mask, types) = truncate_keep_last(ids, mask, types, self.max_seq_len);
            max_tokens = max_tokens.max(ids.len());
            encodings.push((ids, mask, types));
        }
        let real_batch = encodings.len();
        // Pad the batch to a power-of-two bucket (duplicating the last row) so the
        // compiled-plan cache stays small; padded outputs are discarded below.
        let batch = real_batch.next_power_of_two();
        let seq_len = self.bucket_seq_len(max_tokens);

        let mut ids_buf = vec![0i64; batch * seq_len];
        let mut mask_buf = vec![0i64; batch * seq_len];
        let mut type_buf = vec![0i64; batch * seq_len];

        for b in 0..batch {
            let (ids, mask, types) = &encodings[b.min(real_batch - 1)];
            let take = ids.len().min(seq_len);
            let base = b * seq_len;
            ids_buf[base..base + take].copy_from_slice(&ids[..take]);
            mask_buf[base..base + take].copy_from_slice(&mask[..take]);
            type_buf[base..base + take].copy_from_slice(&types[..take]);
        }

        let make_tensor = |buf: Vec<i64>| -> Result<TValue, VectorError> {
            tract_ndarray::Array2::from_shape_vec((batch, seq_len), buf)
                .map(|arr| arr.into_tensor().into())
                .map_err(|e| VectorError::Embedding(format!("ONNX tensor shape error: {e}")))
        };

        let mut inputs: TVec<TValue> = TVec::new();
        inputs.push(make_tensor(ids_buf)?);
        if self.num_inputs >= 2 {
            inputs.push(make_tensor(mask_buf.clone())?);
        }
        if self.num_inputs >= 3 {
            inputs.push(make_tensor(type_buf)?);
        }

        let plan = self.plan_for(batch, seq_len, ephemeral_cache)?;
        let outputs = plan
            .run(inputs)
            .map_err(|e| VectorError::Embedding(format!("ONNX inference failed: {e}")))?;
        let first = outputs
            .first()
            .ok_or_else(|| VectorError::Embedding("ONNX model returned zero outputs".into()))?;
        let view = first
            .to_plain_array_view::<f32>()
            .map_err(|e| VectorError::Embedding(format!("ONNX output f32 view failed: {e}")))?;
        let shape = view.shape();

        let mut out = Vec::with_capacity(real_batch);
        match shape {
            [b_out, hidden] if *b_out == batch && *hidden > 0 => {
                for b in 0..real_batch {
                    let mut v = Vec::with_capacity(*hidden);
                    for h in 0..*hidden {
                        v.push(view[[b, h]]);
                    }
                    if self.normalize {
                        l2_normalize_in_place(&mut v);
                    }
                    out.push(v);
                }
            }
            [b_out, s_out, hidden] if *b_out == batch && *s_out == seq_len && *hidden > 0 => {
                for b in 0..real_batch {
                    let mut v = vec![0.0f32; *hidden];
                    match self.pooling {
                        PoolingStrategy::Cls => {
                            for (h, slot) in v.iter_mut().enumerate() {
                                *slot = view[[b, 0, h]];
                            }
                        }
                        PoolingStrategy::Mean => {
                            let mut weight_sum = 0.0f32;
                            let base = b * seq_len;
                            for s in 0..seq_len {
                                let w = mask_buf[base + s] as f32;
                                if w <= 0.0 {
                                    continue;
                                }
                                weight_sum += w;
                                for (h, slot) in v.iter_mut().enumerate() {
                                    *slot += view[[b, s, h]] * w;
                                }
                            }
                            let denom = weight_sum.max(1e-9);
                            for slot in &mut v {
                                *slot /= denom;
                            }
                        }
                    }
                    if self.normalize {
                        l2_normalize_in_place(&mut v);
                    }
                    out.push(v);
                }
            }
            other => {
                return Err(VectorError::Embedding(format!(
                    "unsupported ONNX embedding output shape: {other:?}"
                )));
            }
        }
        Ok(out)
    }
}

/// Truncate to `max_len` tokens while keeping the final special token (`[SEP]`),
/// matching sentence-transformers / HF `truncation=True` behaviour.
fn truncate_keep_last(
    mut ids: Vec<i64>,
    mut mask: Vec<i64>,
    mut types: Vec<i64>,
    max_len: usize,
) -> (Vec<i64>, Vec<i64>, Vec<i64>) {
    let n = ids.len();
    if n <= max_len || max_len < 2 {
        ids.truncate(max_len.max(1));
        mask.truncate(max_len.max(1));
        types.truncate(max_len.max(1));
        return (ids, mask, types);
    }
    let last = (ids[n - 1], mask[n - 1], types[n - 1]);
    ids.truncate(max_len);
    mask.truncate(max_len);
    types.truncate(max_len);
    ids[max_len - 1] = last.0;
    mask[max_len - 1] = last.1;
    types[max_len - 1] = last.2;
    (ids, mask, types)
}

/// Pure-Rust in-process local ONNX embedder (`tract-onnx` + `tokenizers`), zero Python venv.
pub struct LocalOnnxEmbedder {
    model_name: String,
    batch_size: usize,
    dim: AtomicUsize,
    semaphore: Arc<Semaphore>,
    inner: Arc<OnnxRuntimeInner>,
}

impl LocalOnnxEmbedder {
    pub fn load(cfg: &LocalOnnxEmbeddingConfig, batch_size: usize) -> Result<Self, VectorError> {
        let model_path = cfg.model_path.trim();
        let tokenizer_path = cfg.tokenizer_path.trim();
        if model_path.is_empty() || tokenizer_path.is_empty() {
            return Err(VectorError::Config(
                "local_onnx 需要配置有效的 model_path 与 tokenizer_path".into(),
            ));
        }
        if !Path::new(model_path).is_file() {
            return Err(VectorError::Config(format!(
                "ONNX 模型文件不存在: {model_path}"
            )));
        }
        if !Path::new(tokenizer_path).is_file() {
            return Err(VectorError::Config(format!(
                "Tokenizer 文件不存在: {tokenizer_path}"
            )));
        }
        let tokenizer = tokenizers::from_file(tokenizer_path)
            .map_err(|e| VectorError::Config(format!("加载 tokenizer.json 失败: {e}")))?;
        let base_model = tract_onnx::onnx()
            .model_for_path(model_path)
            .map_err(|e| VectorError::Config(format!("加载 ONNX 模型失败: {e}")))?;
        let num_inputs = base_model
            .input_outlets()
            .map_err(|e| VectorError::Config(format!("读取 ONNX 输入节点失败: {e}")))?
            .len()
            .clamp(1, 3);
        let concurrency = cfg.intra_threads.clamp(1, 64);
        let inner = Arc::new(OnnxRuntimeInner {
            tokenizer,
            base_model,
            num_inputs,
            plans: Mutex::new(HashMap::new()),
            pooling: PoolingStrategy::parse(&cfg.pooling),
            normalize: cfg.normalize,
            max_seq_len: cfg.max_seq_len.clamp(16, 512),
        });
        let probe = inner.run_batch(&["维度探测".to_string()], None)?;
        let probed_dim = probe.first().map_or(0, Vec::len);
        if probed_dim == 0 {
            return Err(VectorError::Embedding("ONNX 模型输出维度为 0".into()));
        }
        let name = if cfg.model_name.trim().is_empty() {
            "local_onnx".to_string()
        } else {
            cfg.model_name.trim().to_string()
        };
        Ok(Self {
            model_name: name,
            batch_size: batch_size.clamp(1, 256),
            dim: AtomicUsize::new(probed_dim),
            semaphore: Arc::new(Semaphore::new(concurrency)),
            inner,
        })
    }
}

#[async_trait]
impl Embedder for LocalOnnxEmbedder {
    fn provider_kind(&self) -> EmbedderKind {
        EmbedderKind::LocalOnnx
    }

    fn model_name(&self) -> &str {
        &self.model_name
    }

    fn dimension(&self) -> Option<usize> {
        let d = self.dim.load(Ordering::Acquire);
        (d > 0).then_some(d)
    }

    async fn embed_batch(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, VectorError> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        if texts.len() == 1 {
            let permit = Arc::clone(&self.semaphore)
                .acquire_owned()
                .await
                .map_err(|_| VectorError::Embedding("ONNX semaphore closed".into()))?;
            let inner = Arc::clone(&self.inner);
            let batch_vec = texts.to_vec();
            let vecs = tokio::task::spawn_blocking(move || {
                let _permit = permit;
                inner.run_batch(&batch_vec, None)
            })
            .await
            .map_err(|e| VectorError::Embedding(format!("ONNX worker join failed: {e}")))??;
            if let Some(first) = vecs.first() {
                self.dim.store(first.len(), Ordering::Release);
            }
            return Ok(vecs);
        }

        // Call-scoped plan cache for multi-batch chunks; dropped immediately after this batch
        // returns so large batch plans never pin multi-GB weights in steady-state RAM.
        let ephemeral_plans: Arc<PlanCache> = Arc::new(Mutex::new(HashMap::new()));
        // Sort by length so each chunk pads to a tight sequence bucket, then run the
        // chunks concurrently (tract is single-threaded per run) and restore order.
        let mut order: Vec<usize> = (0..texts.len()).collect();
        order.sort_by_key(|&i| texts[i].chars().count());
        let mut handles = Vec::new();
        for idx_chunk in order.chunks(self.batch_size) {
            let permit = Arc::clone(&self.semaphore)
                .acquire_owned()
                .await
                .map_err(|_| VectorError::Embedding("ONNX semaphore closed".into()))?;
            let inner = Arc::clone(&self.inner);
            let cache = Arc::clone(&ephemeral_plans);
            let batch_vec: Vec<String> = idx_chunk.iter().map(|&i| texts[i].clone()).collect();
            let idxs = idx_chunk.to_vec();
            handles.push(tokio::task::spawn_blocking(move || {
                let _permit = permit;
                inner.run_batch(&batch_vec, Some(&cache)).map(|v| (idxs, v))
            }));
        }
        let mut all: Vec<Vec<f32>> = vec![Vec::new(); texts.len()];
        for h in handles {
            let (idxs, vecs) = h
                .await
                .map_err(|e| VectorError::Embedding(format!("ONNX worker join failed: {e}")))??;
            if let Some(first) = vecs.first() {
                self.dim.store(first.len(), Ordering::Release);
            }
            for (i, v) in idxs.into_iter().zip(vecs) {
                all[i] = v;
            }
        }
        Ok(all)
    }
}

#[derive(Debug, Serialize)]
struct OpenAiEmbeddingsRequest<'a> {
    model: &'a str,
    input: &'a [String],
    #[serde(skip_serializing_if = "Option::is_none")]
    dimensions: Option<usize>,
}

#[derive(Debug, Deserialize)]
struct OpenAiEmbeddingItem {
    index: usize,
    embedding: Vec<f32>,
}

#[derive(Debug, Deserialize)]
struct OpenAiEmbeddingsResponse {
    data: Vec<OpenAiEmbeddingItem>,
}

/// Cloud / OpenAI-compatible `/embeddings` API embedder (OpenAI, SiliconFlow, DashScope, Ollama, llama-server, etc.).
pub struct RemoteApiEmbedder {
    endpoint_url: String,
    api_key: String,
    model_name: String,
    requested_dim: Option<usize>,
    locked_dim: AtomicUsize,
    batch_size: usize,
    client: reqwest::Client,
}

impl RemoteApiEmbedder {
    pub fn new(cfg: &RemoteApiEmbeddingConfig, batch_size: usize) -> Result<Self, VectorError> {
        let base = cfg.base_url.trim().trim_end_matches('/');
        if base.is_empty() {
            return Err(VectorError::Config(
                "remote_api 需要配置有效的 vector_memory.embedding.remote_api.base_url".into(),
            ));
        }
        let model = cfg.model.trim();
        if model.is_empty() {
            return Err(VectorError::Config(
                "remote_api 需要配置有效的 vector_memory.embedding.remote_api.model".into(),
            ));
        }
        let api_key = env::var("AN0_EMBEDDING_API_KEY")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| cfg.api_key.trim().to_string());

        let endpoint_url = if base.ends_with("/embeddings") {
            base.to_string()
        } else {
            format!("{base}/embeddings")
        };

        let timeout = Duration::from_millis(cfg.timeout_ms.clamp(1000, 120_000));
        let mut builder = reqwest::Client::builder().timeout(timeout);
        if !cfg.use_proxy {
            builder = builder.no_proxy();
        }
        let client = builder
            .build()
            .map_err(|e| VectorError::Config(format!("初始化 Embedding HTTP 客户端失败: {e}")))?;

        let init_dim = cfg.dimensions.filter(|&d| d > 0).unwrap_or(0);
        Ok(Self {
            endpoint_url,
            api_key,
            model_name: model.to_string(),
            requested_dim: cfg.dimensions.filter(|&d| d > 0),
            locked_dim: AtomicUsize::new(init_dim),
            batch_size: batch_size.clamp(1, 256),
            client,
        })
    }

    async fn embed_chunk(&self, chunk: &[String]) -> Result<Vec<Vec<f32>>, VectorError> {
        let body = OpenAiEmbeddingsRequest {
            model: &self.model_name,
            input: chunk,
            dimensions: self.requested_dim,
        };

        let mut last_err = String::new();
        for attempt in 0..2 {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_millis(180)).await;
            }
            let mut req = self.client.post(&self.endpoint_url).json(&body);
            if !self.api_key.is_empty() {
                req = req.bearer_auth(&self.api_key);
            }
            let resp = match req.send().await {
                Ok(r) => r,
                Err(e) => {
                    last_err = sanitize_log_text(&e.to_string());
                    if attempt == 0 && (e.is_connect() || e.is_request()) {
                        continue;
                    }
                    return Err(VectorError::Embedding(format!(
                        "远程 Embedding 请求失败: {last_err}"
                    )));
                }
            };
            let status = resp.status();
            if !status.is_success() {
                let text = resp.text().await.unwrap_or_default();
                let snippet: String = sanitize_log_text(&text).chars().take(240).collect();
                last_err = format!("HTTP {}: {snippet}", status.as_u16());
                if attempt == 0 && status.is_server_error() {
                    continue;
                }
                return Err(VectorError::Embedding(format!(
                    "远程 Embedding 接口错误 ({last_err})"
                )));
            }
            let mut parsed: OpenAiEmbeddingsResponse = resp.json().await.map_err(|e| {
                VectorError::Embedding(format!(
                    "解析远程 Embedding JSON 失败: {}",
                    sanitize_log_text(&e.to_string())
                ))
            })?;
            if parsed.data.len() != chunk.len() {
                return Err(VectorError::Embedding(format!(
                    "远程 Embedding 返回条数失配: 期望 {}, 实际 {}",
                    chunk.len(),
                    parsed.data.len()
                )));
            }
            parsed.data.sort_by_key(|item| item.index);

            let mut out = Vec::with_capacity(parsed.data.len());
            for mut item in parsed.data {
                if item.embedding.is_empty() {
                    return Err(VectorError::Embedding("远程 Embedding 返回空向量".into()));
                }
                let expected = self.locked_dim.load(Ordering::Acquire);
                if expected == 0 {
                    self.locked_dim.store(item.embedding.len(), Ordering::Release);
                } else if item.embedding.len() != expected {
                    return Err(VectorError::Embedding(format!(
                        "远程 Embedding 维度不一致: 期望 {expected}, 实际 {}",
                        item.embedding.len()
                    )));
                }
                l2_normalize_in_place(&mut item.embedding);
                out.push(item.embedding);
            }
            return Ok(out);
        }
        Err(VectorError::Embedding(format!(
            "远程 Embedding 请求失败: {last_err}"
        )))
    }
}

#[async_trait]
impl Embedder for RemoteApiEmbedder {
    fn provider_kind(&self) -> EmbedderKind {
        EmbedderKind::RemoteApi
    }

    fn model_name(&self) -> &str {
        &self.model_name
    }

    fn dimension(&self) -> Option<usize> {
        let d = self.locked_dim.load(Ordering::Acquire);
        (d > 0).then_some(d)
    }

    async fn embed_batch(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, VectorError> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        let mut all = Vec::with_capacity(texts.len());
        for chunk in texts.chunks(self.batch_size) {
            let vecs = self.embed_chunk(chunk).await?;
            all.extend(vecs);
        }
        Ok(all)
    }
}

pub fn build_embedder_from_config(cfg: &EmbeddingConfig) -> Result<Arc<dyn Embedder>, VectorError> {
    let batch = cfg.batch_size.clamp(1, 256);
    match cfg.provider {
        EmbeddingProviderKind::LocalOnnx => {
            Ok(Arc::new(LocalOnnxEmbedder::load(&cfg.local_onnx, batch)?))
        }
        EmbeddingProviderKind::RemoteApi => {
            Ok(Arc::new(RemoteApiEmbedder::new(&cfg.remote_api, batch)?))
        }
    }
}

/// Character-n-gram deterministic hash embedder for fast offline testing & benchmarks.
pub struct DeterministicHashEmbedder {
    model_name: String,
    dim: usize,
    kind: EmbedderKind,
}

impl DeterministicHashEmbedder {
    pub fn new(model_name: impl Into<String>, dim: usize) -> Self {
        Self {
            model_name: model_name.into(),
            dim: dim.max(8),
            kind: EmbedderKind::LocalOnnx,
        }
    }

    pub fn with_kind(mut self, kind: EmbedderKind) -> Self {
        self.kind = kind;
        self
    }
}

#[async_trait]
impl Embedder for DeterministicHashEmbedder {
    fn provider_kind(&self) -> EmbedderKind {
        self.kind
    }

    fn model_name(&self) -> &str {
        &self.model_name
    }

    fn dimension(&self) -> Option<usize> {
        Some(self.dim)
    }

    async fn embed_batch(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, VectorError> {
        let mut out = Vec::with_capacity(texts.len());
        for t in texts {
            let mut vec = vec![0.0f32; self.dim];
            let chars: Vec<char> = t.chars().filter(|c| !c.is_whitespace()).collect();
            if chars.is_empty() {
                vec[0] = 1.0;
                out.push(vec);
                continue;
            }
            // Unigram + bigram feature hashing preserves lexical & semantic overlap in tests
            for (idx, &ch) in chars.iter().enumerate() {
                let mut h1 = Sha1::new();
                h1.update(ch.to_string().as_bytes());
                let d1 = h1.finalize();
                let slot1 = (u32::from_le_bytes([d1[0], d1[1], d1[2], d1[3]]) as usize) % self.dim;
                let sign1 = if d1[4] & 1 == 0 { 1.0 } else { -1.0 };
                vec[slot1] += sign1;

                if let Some(&next) = chars.get(idx + 1) {
                    let mut h2 = Sha1::new();
                    h2.update(ch.to_string().as_bytes());
                    h2.update(next.to_string().as_bytes());
                    let d2 = h2.finalize();
                    let slot2 =
                        (u32::from_le_bytes([d2[0], d2[1], d2[2], d2[3]]) as usize) % self.dim;
                    let sign2 = if d2[4] & 1 == 0 { 1.5 } else { -1.5 };
                    vec[slot2] += sign2;
                }
            }
            l2_normalize_in_place(&mut vec);
            out.push(vec);
        }
        Ok(out)
    }
}
