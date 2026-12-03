# Evaluating the task classifier

Does the optional [task classifier](task-classifier.md) route better than the rules alone
([#93](https://github.com/brokspace/brok-agent/issues/93))?

## What would count as a benefit

Written, with the fixtures [`routing_eval_v1.json`](../fixtures/routing_eval_v1.json), before the classifier saw
them. Only a suggested role changes anything, and only `reviewer` and `planner` differ from the default, so:

1. at least **60%** of the code review and architecture requests reach their role (without the classifier: 0%);
2. at most **5%** of all the other requests, vague ones included, are moved away from the default;
3. the p95 latency it adds is at most **50 ms**.

Memory and download size are reported for the maintainer to weigh.

## Result (2026-12-03, `e5-small-proto-v1`)

104 requests in English and Portuguese: 10 per category and 24 vague or adversarial ones. Intel i9-10900KF (no
AVX-512), Linux container limited to 8 CPUs, release build. Two runs of the classifier gave identical results.

| | Criterion | `int8` (default) | `full` |
|---|---|---|---|
| Review and design requests at their role (rules only: 0 of 20) | at least 60% | 14 of 20 (70%) | 12 of 20 (60%) |
| Other requests moved off the default (rules only: 0 of 84) | at most 5% | 4 of 84 (4.8%) | 3 of 84 (3.6%) |
| Latency p95 (p50) | at most 50 ms | 3.4 ms (2.8) | 5.0 ms (4.4) |
| Requests it abstained on | | 66 of 104 | 66 of 104 |
| Vague requests answered | | 4 of 24 | 4 of 24 |
| Download (model and tokenizer) | | 135 MB | 487 MB |
| Memory added (RSS) | | 430 MB | 807 MB |
| Model calls, with and without | | 104 and 104 | 104 and 104 |
| Estimated prompt tokens, with and without | | 4343 and 4343 | 4343 and 4343 |

**All three criteria are met, two of them barely**: one more request moved by mistake would fail the second for
`int8`, and one fewer reaching its role would fail the first for `full`.

By category (right / wrong / abstained, out of 10):

| Category | `int8` | `full` |
|---|---|---|
| `code_review` | 9 / 0 / 1 | 9 / 0 / 1 |
| `commit_message` | 6 / 0 / 4 | 7 / 0 / 3 |
| `architecture_design` | 5 / 0 / 5 | 3 / 0 / 7 |
| `general_question` | 5 / 0 / 5 | 6 / 0 / 4 |
| `test_generation` | 3 / 1 / 6 | 4 / 1 / 5 |
| `debugging` | 3 / 0 / 7 | 3 / 0 / 7 |
| `code_generation` | 0 / 1 / 9 | 1 / 0 / 9 |
| `code_explanation` | 0 / 1 / 9 | 0 / 0 / 10 |

- It is good at review requests and nearly useless for explanation and generation. Those two need no other role,
  so abstaining costs nothing there.
- Every request moved by mistake went to the **reviewer** ("tell me about your day", "are you sure?", "make sure
  the retry logic is covered by specs"): that category attracts vague text.

## What this does not show

- **Whether answers get better.** Reaching the `reviewer` provider only helps if that model reviews better than
  the default one. No hosted or real model was asked: the providers were test servers.
- **Token or cost savings.** The calls and prompts are the same; only who receives them changes, and a different
  provider may cost more. Provider-reported usage is not read by the agent, and the tokens above are its own
  estimate, without retrieved context.
- **Real traffic.** One person wrote the prototypes and both sets, and 20 requests decide the first criterion.
- A few keywords ("review", "diff", "architecture") might route as well for no memory; that was not measured.
- The recommended workflow is not applied, so its cost (2 calls for `review`, 4 for `panel`) is not measured.

Nothing is stored or logged but category, role and numbers; the classifier keeps no text. With the classifier
off, or a provider named, routing is exactly as without it (tested in every build).

## Run it

No network or credentials are needed once the model files are on disk:

```sh
BROK_E5_DIR=<folder> cargo test --release --features onnx -- --ignored --nocapture evaluation
```
