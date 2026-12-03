//! `intfloat/multilingual-e5-small` on ONNX Runtime, read from a folder on
//! this machine and checked against the checksums of the pinned revision.
//! Nothing is downloaded.
//!
//! The model is a BERT network with an XLM-RoBERTa tokenizer, so its ONNX
//! files also take `token_type_ids`: all zeros, as for any single sentence.

use std::borrow::Cow;
use std::io::Read;
use std::path::Path;
use std::sync::{Mutex, PoisonError};

use anyhow::{Context, Result, anyhow, ensure};
use ort::session::builder::GraphOptimizationLevel;
use ort::session::{Session, SessionInputValue};
use ort::value::Tensor;
use sha2::{Digest, Sha256};
use tokenizers::{Tokenizer, TruncationParams};

use super::classifier::Embed;
use crate::settings::ModelVariant;

const MAX_TOKENS: usize = 512;

/// File name and SHA-256 at revision `614241f622f53c4eeff9890bdc4f31cfecc418b3`.
const TOKENIZER: (&str, &str) = ("tokenizer.json", "0b44a9d7b51c3c62626640cda0e2c2f70fdacdc25bbbd68038369d14ebdf4c39");
const FULL: (&str, &str) = ("model.onnx", "ca456c06b3a9505ddfd9131408916dd79290368331e7d76bb621f1cba6bc8665");
const INT8: (&str, &str) =
    ("model_qint8_avx512_vnni.onnx", "dd476dd0c2514e9b9be83aeb3853fac0763e0bdf4a71645407587d77c48a2d88");

/// The bytes of a file of the model, only if they are the pinned ones. What is
/// loaded is what was checked.
fn verified(dir: &Path, (name, expected): (&str, &str)) -> Result<Vec<u8>> {
    let path = dir.join(name);
    let mut bytes = Vec::new();
    std::fs::File::open(&path)
        .and_then(|mut file| file.read_to_end(&mut bytes))
        .with_context(|| format!("reading {}", path.display()))?;
    let found: String = Sha256::digest(&bytes).iter().map(|b| format!("{b:02x}")).collect();
    ensure!(found == expected, "{} does not match its pinned SHA-256", path.display());
    Ok(bytes)
}

pub(super) struct E5 {
    session: Mutex<Session>,
    tokenizer: Tokenizer,
    inputs: Vec<String>,
}

impl E5 {
    pub(super) fn load(dir: &Path, variant: ModelVariant) -> Result<Self> {
        let file = match variant {
            ModelVariant::Full => FULL,
            ModelVariant::Int8 => INT8,
        };
        let mut tokenizer = Tokenizer::from_bytes(verified(dir, TOKENIZER)?).map_err(|e| anyhow!("tokenizer: {e}"))?;
        tokenizer
            .with_truncation(Some(TruncationParams { max_length: MAX_TOKENS, ..Default::default() }))
            .map_err(|e| anyhow!("tokenizer: {e}"))?;
        let model = verified(dir, file)?;
        let environment = ort::init().with_name("brok-agent").build().context("initializing ONNX Runtime")?;
        let session = Session::builder(&environment)?
            .with_optimization_level(GraphOptimizationLevel::Level3)
            .map_err(ort::Error::<()>::from)?
            .with_intra_threads(4)
            .map_err(ort::Error::<()>::from)?
            .commit_from_memory(&model)
            .context("loading the ONNX model")?;
        let inputs = session.inputs().iter().map(|input| input.name().to_owned()).collect();
        Ok(Self { session: Mutex::new(session), tokenizer, inputs })
    }
}

impl Embed for E5 {
    /// Mean of the token vectors the attention mask keeps, L2-normalized.
    fn embed(&self, text: &str) -> Result<Vec<f32>> {
        let encoding = self.tokenizer.encode(text, true).map_err(|e| anyhow!("tokenizing: {e}"))?;
        let ids: Vec<i64> = encoding.get_ids().iter().map(|&id| i64::from(id)).collect();
        let mask: Vec<i64> = encoding.get_attention_mask().iter().map(|&m| i64::from(m)).collect();
        let shape = [1, ids.len()];
        let mut inputs: Vec<(Cow<'_, str>, SessionInputValue<'_>)> = Vec::new();
        for name in &self.inputs {
            let data = match name.as_str() {
                "input_ids" => ids.clone(),
                "attention_mask" => mask.clone(),
                "token_type_ids" => vec![0; ids.len()],
                other => return Err(anyhow!("unexpected model input `{other}`")),
            };
            inputs.push((Cow::Owned(name.clone()), Tensor::from_array((shape, data))?.into()));
        }
        let mut session = self.session.lock().unwrap_or_else(PoisonError::into_inner);
        let outputs = session.run(inputs)?;
        let (out_shape, hidden) = outputs[0].try_extract_tensor::<f32>()?;
        let width = usize::try_from(*out_shape.last().context("empty output shape")?)?;
        Ok(pool(hidden, &mask, width))
    }
}

fn pool(hidden: &[f32], mask: &[i64], width: usize) -> Vec<f32> {
    let mut pooled = vec![0f32; width];
    let mut kept = 0f32;
    for (row, _) in hidden.chunks_exact(width).zip(mask).filter(|(_, m)| **m != 0) {
        pooled.iter_mut().zip(row).for_each(|(sum, v)| *sum += v);
        kept += 1.0;
    }
    pooled.iter_mut().for_each(|v| *v /= kept.max(1.0));
    let norm = pooled.iter().map(|v| v * v).sum::<f32>().sqrt().max(1e-12);
    pooled.iter_mut().for_each(|v| *v /= norm);
    pooled
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pooling_skips_masked_tokens_and_normalizes() {
        let pooled = pool(&[3.0, 4.0, 100.0, 100.0], &[1, 0], 2);
        assert!((pooled[0] - 0.6).abs() < 1e-6 && (pooled[1] - 0.8).abs() < 1e-6, "{pooled:?}");
    }

    #[test]
    fn an_altered_file_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(TOKENIZER.0), "{}").unwrap();
        let error = E5::load(dir.path(), ModelVariant::Full).err().unwrap().to_string();
        assert!(error.contains("pinned SHA-256"), "{error}");
    }
}
