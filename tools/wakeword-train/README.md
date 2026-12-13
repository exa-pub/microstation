# wakeword-train

The pipeline behind `crates/wakeword/models`: synthetic speech of the phrase, augmented negative
audio, training, presets, held-out evaluation, export into the crate.

**Not here:** detection itself. Features and scores come from the device code through `ffi/`,
so the trainer measures exactly what the firmware runs.

**Layer:** host tool over `wakeword`. Results: [EVALUATION.md](EVALUATION.md); data licences:
[notice](../../docs/decisions/wake-word-training-data.md).

## Run

```sh
pip install -r requirements.txt      # Python 3.12, CPU; Rust for ffi/
./run.sh                             # every step, in order
./run.sh evaluate install            # or some steps (list: run.sh header)
```

`run.sh` is the recipe of the shipped models. A rerun gives equivalent,
not bit-identical, weights. `python3 model.py <checkpoint.pt> <out.wwm>` re-exports a
checkpoint.

## Data

Everything goes to `$WAKEWORD_DATA` (default `.target/wakeword-data`, several GB): downloads,
synthetic speech, features, checkpoints, evaluation runs. `evaluate.py slice` writes
`$WAKEWORD_DATA/evalset`, which the crate and station tests use when it is there.
