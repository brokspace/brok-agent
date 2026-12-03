# Task classifier

An optional local model that guesses what a question is about, so that routing can send it to a suitable role.
It is experimental, off by default, and **not part of the released binaries**.

## What it does

The question (cut to 2000 characters; never code, files, skills or history) is embedded with
`intfloat/multilingual-e5-small` and compared with the centre of each category's example sentences
([`assets/prototypes_v1.json`](../assets/prototypes_v1.json), English and Portuguese). Version: `e5-small-proto-v1`.

| Category | Role suggested | Workflow reported |
|---|---|---|
| `code_review` | `reviewer` | `review` |
| `debugging` | `primary` | `review` |
| `architecture_design` | `planner` | `panel` |
| `code_explanation`, `code_generation`, `test_generation`, `commit_message`, `general_question` | `primary` | none |

- The role is used only when it is set in `llm.roles`. Routing still decides: `--provider`, your rules and
  `local_only_roles` come first.
- The workflow and the complexity (`low`, `medium`, `high`, from length, file names and a few words) are only
  logged. A workflow costs several model calls, so it is never started for you.
- `confidence` is a cosine similarity, **not a probability**. None of this is a security control.
- When unsure, unavailable, slow or failing, nothing is suggested and the log says why.

## Setting it up

1. Build with the feature (ONNX Runtime has no prebuilt files for Intel Macs, and its Linux build needs a newer
   glibc than Ubuntu 20.04's): `cargo build --release --features onnx`.
2. Download the files of the pinned revision yourself. The agent never does.

   ```sh
   dir="$HOME/.cache/brokspace/models/multilingual-e5-small"; mkdir -p "$dir"
   base=https://huggingface.co/intfloat/multilingual-e5-small/resolve/614241f622f53c4eeff9890bdc4f31cfecc418b3
   curl -L -o "$dir/tokenizer.json" "$base/tokenizer.json"
   curl -L -o "$dir/model_qint8_avx512_vnni.onnx" "$base/onnx/model_qint8_avx512_vnni.onnx"
   # or, for variant: full
   curl -L -o "$dir/model.onnx" "$base/onnx/model.onnx"
   ```

3. In `.brokspace/brok.yml` (`~` is not expanded; a relative path starts at the workspace root):

   ```yaml
   shards:
     brok-agent:
       settings:
         orchestration:
           enabled: true
           classifier:
             enabled: true
             model_dir: /home/you/.cache/brokspace/models/multilingual-e5-small
             variant: int8          # or full
             min_confidence: 0.82
             min_margin: 0.01
             timeout_ms: 500
   ```

The agent's manifest declares that it reads the workspace; a model folder outside it is read as well (brok does
not enforce file permissions yet).

## The model

| | |
|---|---|
| Model | [intfloat/multilingual-e5-small](https://huggingface.co/intfloat/multilingual-e5-small), revision `614241f622f53c4eeff9890bdc4f31cfecc418b3` |
| License | MIT (model card). Brokspace does not redistribute the weights; if you do, keep its copyright and license notice. |
| `tokenizer.json` | `0b44a9d7b51c3c62626640cda0e2c2f70fdacdc25bbbd68038369d14ebdf4c39` |
| `model.onnx` | `ca456c06b3a9505ddfd9131408916dd79290368331e7d76bb621f1cba6bc8665` |
| `model_qint8_avx512_vnni.onnx` | `dd476dd0c2514e9b9be83aeb3853fac0763e0bdf4a71645407587d77c48a2d88` |

It is a BERT network with an XLM-RoBERTa tokenizer: the ONNX files take `token_type_ids`, passed as zeros.

## Measured

Fixtures [`task_classifier_v1.json`](../fixtures/task_classifier_v1.json): 48 requests (EN and PT, not used to
write the prototypes) and 16 vague or adversarial ones. Intel i9-10900KF, no AVX-512, Linux container limited
to 8 CPUs, release build.

| | `int8` | `full` |
|---|---|---|
| Best category right, before thresholds | 31 / 48 | 32 / 48 |
| Answered (the rest abstain) | 19 / 48 | 18 / 48 |
| Right among the answered | 18 / 19 | 18 / 18 |
| Vague requests wrongly answered | 3 / 16 | 3 / 16 |
| Load, with checksums and prototypes | 1.2 s | 2.8 s |
| Memory added (RSS) | 430 MB | 807 MB |
| Latency p50 / p95 | 3.1 / 4.0 ms | 4.3 / 5.0 ms |

Read these with care:

- **It abstains on most requests**, and one in three best guesses is wrong without the thresholds.
- The similarity hardly tells a vague request from a clear one; the margin does most of the filtering, so
  raising `min_confidence` is of little use.
- Centroids were chosen over the closest example and the mean of the three closest, and the thresholds were
  picked, **on these same fixtures**: the figures are optimistic. The set is small and written by hand.
- Routing with and without it is compared in [the evaluation](task-classifier-evaluation.md); whether answers get better is not measured.

Run it again:

```sh
BROK_E5_DIR=<folder> cargo test --release --features onnx -- --ignored --nocapture evaluation
```
