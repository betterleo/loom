//! Optional built-in embedding channel (FR-68, channel B).
//!
//! Runs a small BERT-family sentence model locally with Candle. Deliberately
//! feature-gated: the default build stays free of an inference runtime and a
//! 100MB model payload. When the directory or manifest is missing, the caller
//! falls back to the backend embedding endpoint and records the switch.

use std::path::Path;

use candle_core::{DType, Device, Tensor};
use candle_nn::VarBuilder;
use candle_transformers::models::bert::{BertModel, Config};
use loom_core::{LoomError, LoomResult};
use sha2::{Digest, Sha256};
use tokenizers::Tokenizer;

pub struct BuiltinEmbedder {
    model: BertModel,
    tokenizer: Tokenizer,
    device: Device,
    dim: usize,
    digest: String,
}

impl BuiltinEmbedder {
    pub fn load(dir: &Path) -> Result<Self, String> {
        let config_path = dir.join("config.json");
        let weights_path = dir.join("model.safetensors");
        let tokenizer_path = dir.join("tokenizer.json");
        for p in [&config_path, &weights_path, &tokenizer_path] {
            if !p.exists() {
                return Err(format!("内置嵌入模型缺少 {}", p.display()));
            }
        }

        let digest = sha256_file(&weights_path).map_err(|e| e.to_string())?;

        // Optional integrity manifest: one "sha256  filename" line per file.
        let manifest = dir.join("SHA256SUMS");
        if manifest.exists() {
            verify_manifest(&manifest, &weights_path, &digest)?;
        }

        let cfg_text = std::fs::read_to_string(&config_path).map_err(|e| e.to_string())?;
        let cfg: Config = serde_json::from_str(&cfg_text).map_err(|e| format!("config.json 非法: {e}"))?;
        let device = Device::Cpu;

        // SAFETY: mmap of a file we just hashed and that the user installed.
        let vb = unsafe {
            VarBuilder::from_mmaped_safetensors(&[weights_path], DType::F32, &device)
                .map_err(|e| e.to_string())?
        };
        let model = BertModel::load(vb, &cfg).map_err(|e| e.to_string())?;
        let tokenizer = Tokenizer::from_file(&tokenizer_path).map_err(|e| e.to_string())?;

        Ok(Self { model, tokenizer, device, dim: cfg.hidden_size, digest })
    }

    pub fn dim(&self) -> usize {
        self.dim
    }

    pub fn digest(&self) -> &str {
        &self.digest
    }

    /// Mean-pooled, L2-normalized sentence embeddings.
    pub fn embed(&self, texts: &[String]) -> LoomResult<Vec<Vec<f32>>> {
        if texts.is_empty() {
            return Ok(vec![]);
        }
        let encodings = self
            .tokenizer
            .encode_batch(texts.to_vec(), true)
            .map_err(|e| LoomError::Internal(format!("分词失败: {e}")))?;

        let batch = encodings.len();
        let seq = encodings.iter().map(|e| e.get_ids().len()).max().unwrap_or(1).max(1);

        let mut ids = Vec::with_capacity(batch * seq);
        let mut types = Vec::with_capacity(batch * seq);
        let mut mask = Vec::with_capacity(batch * seq);
        for e in &encodings {
            let len = e.get_ids().len();
            ids.extend_from_slice(e.get_ids());
            types.extend_from_slice(e.get_type_ids());
            mask.extend(std::iter::repeat_n(1u32, len));
            for _ in len..seq {
                ids.push(0);
                types.push(0);
                mask.push(0);
            }
        }

        let input_ids = Tensor::from_vec(ids, (batch, seq), &self.device)
            .map_err(|e| LoomError::Internal(e.to_string()))?;
        let type_ids = Tensor::from_vec(types, (batch, seq), &self.device)
            .map_err(|e| LoomError::Internal(e.to_string()))?;
        let attention = Tensor::from_vec(mask, (batch, seq), &self.device)
            .map_err(|e| LoomError::Internal(e.to_string()))?;

        let out = self
            .model
            .forward(&input_ids, &type_ids, Some(&attention))
            .map_err(|e| LoomError::Internal(format!("前向计算失败: {e}")))?;

        let m = attention
            .to_dtype(DType::F32)
            .and_then(|t| t.unsqueeze(2))
            .map_err(|e| LoomError::Internal(e.to_string()))?;
        let summed = out
            .broadcast_mul(&m)
            .and_then(|t| t.sum(1))
            .map_err(|e| LoomError::Internal(e.to_string()))?;
        let counts = m
            .sum(1)
            .and_then(|t| t.clamp(1e-9, 1e9))
            .map_err(|e| LoomError::Internal(e.to_string()))?;
        let mean = summed
            .broadcast_div(&counts)
            .map_err(|e| LoomError::Internal(e.to_string()))?;
        let norm = mean
            .sqr()
            .and_then(|t| t.sum_keepdim(1))
            .and_then(|t| t.sqrt())
            .map_err(|e| LoomError::Internal(e.to_string()))?;
        let normalized = mean
            .broadcast_div(&norm)
            .map_err(|e| LoomError::Internal(e.to_string()))?;

        normalized.to_vec2::<f32>().map_err(|e| LoomError::Internal(e.to_string()))
    }
}

fn sha256_file(path: &Path) -> std::io::Result<String> {
    use std::io::Read;
    let mut f = std::fs::File::open(path)?;
    let mut h = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(hex::encode(h.finalize()))
}

fn verify_manifest(manifest: &Path, weights: &Path, actual: &str) -> Result<(), String> {
    let name = weights.file_name().and_then(|n| n.to_str()).unwrap_or("model.safetensors");
    let text = std::fs::read_to_string(manifest).map_err(|e| e.to_string())?;
    for line in text.lines() {
        let mut it = line.split_whitespace();
        let (Some(expected), Some(file)) = (it.next(), it.next()) else { continue };
        if file.trim_start_matches('*') == name {
            if !expected.eq_ignore_ascii_case(actual) {
                return Err(format!("{name} 摘要校验失败：期望 {expected}，实际 {actual}"));
            }
            return Ok(());
        }
    }
    Err(format!("SHA256SUMS 中未找到 {name} 的记录"))
}
