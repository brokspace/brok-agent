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
