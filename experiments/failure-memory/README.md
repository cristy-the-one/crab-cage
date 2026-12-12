# Do prior wrong answers help the next proposal?

Both arms solved 7 of 8 task/seed pairs. They solved the same pairs. Leave
failure memory opt-in. The guided runs used two fewer completed model calls
and less total time, but one merge-ranges pair accounts for nearly all the
difference. Median elapsed time was 7.75 seconds without guidance and 7.90
with it. This small pilot does not establish a general speed or solve-rate gain.

| Nugget | Seed | Baseline seconds | Guided seconds | Completed calls (base / guided) | Guided calls with hints |
|---|---:|---:|---:|---:|---:|
| merge-ranges | 17 | timeout | timeout | 3 / 3 | 3 |
| merge-ranges | 29 | 34.25 | 11.17 | 3 / 1 | 1 |
| normalize-path | 17 | 10.24 | 10.21 | 1 / 1 | 1 |
| normalize-path | 29 | 7.53 | 8.97 | 1 / 1 | 1 |
| run-lengths | 17 | 7.96 | 6.83 | 1 / 1 | 1 |
| run-lengths | 29 | 6.01 | 6.68 | 1 / 1 | 1 |
| sum-squares | 17 | 3.76 | 2.42 | 1 / 1 | 0 |
| sum-squares | 29 | 2.51 | 2.36 | 1 / 1 | 0 |
| Total | | 107.27 | 83.65 | 12 / 10 | 8 |

Each arm recorded 20 candidates, including the seeds and automated repairs.
On sum-squares the only historical example duplicated the seed's current
failure, so the two guided runs got no extra text. On normalize-path both
guided winners needed automatic repair. On merge-ranges seed 17 both arms
failed to get past syntax errors before the deadline. The failure examples
describe behavior and cannot by themselves fix syntax.

## Protocol

The four JSON files here are frozen Grap exports from earlier model-ladder
runs. For each pass-all nugget with recorded failures, select the run with
the most distinct failed case IDs, breaking ties by number of failure records
then descending path. No new run contributes evidence to a later run.
The files only contain case data and counts. Keep these fixtures fixed when
comparing different models.

Run a release build on Windows with Lust 0.4.2, a warm local Gemma 4
(gemma4:latest on an RTX 5080 Laptop GPU), one worker and default repair.
The trial used a loopback adapter forwarding the messages, temperature and
seed to Ollama /api/chat with think=false, stream=false and num_predict=900.
It returned the assistant message as an OpenAI-compatible choice. Other
endpoints or model revisions may produce different results.

Example guided invocation from the repository root, with the local endpoint
and absolute Lust binary path set in the environment:

    target/release/crab-cage run nuggets/merge-ranges --out trial/guided-29 \
      --backend local --model gemma4:latest --endpoint "$ENDPOINT" \
      --seed 29 --budget 10 --lust-bin "$LUST_BIN" \
      --failure-memory experiments/failure-memory/merge-ranges.json

Use a fresh output directory for each arm. Omit only the failure-memory option
for baseline. Run the four tasks alphabetically, alternating which arm starts,
baseline first for seed 17 and guided first for seed 29. Limit each process
externally to 35 seconds including startup and verification. Let any pending
model response drain before starting the next arm. Count a solve only when
the journal contains a proven zero. Count completed model replies from the
prompt logs. The two timeouts measured 35.01 seconds each including termination.
Offline export time and model warmup are excluded. Other local build and test
work overlapped part of the pilot, so small timing differences are noisy.
