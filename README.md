![The logo of bless, a red crab below a bright star](branding/logo/bless_logo.png)

# bless

A command line wrapper for repeated runs, with metadata and lightweight
tracking. Wraps any command, captures stdout/stderr with timestamps, writes
compressed gzip logs, and optionally stores results in MongoDB.

## Why

During development, a full interface to HPC oriented workflow engines like
AiiDA, Fireworks, Jobflow, and the like is typically too heavy, and more
importantly, the API is often not stable. `bless` provides a minimal layer that
records what was run, when, and what it produced, without imposing any workflow
structure. It can also be used alongside `pychum` and workflow runners like
Snakemake to store metadata more generically.

## Design

`bless` uses `tokio::process` for async subprocess execution with concurrent
stdout/stderr streaming. The wrapped command's exit code is passed through via
`ExitCode`, so scripts and CI can inspect the real status. All errors are
represented as `BlessError` (via `thiserror`), covering I/O, MongoDB, and
logger init.

### Log levels

- `TRACE` -- additional metadata written by `bless` (label, uuid; duration
  unless `--use-mongodb`)
- `INFO` -- stdout of the wrapped command
- `WARN` -- stderr of the wrapped command
- `ERROR` -- bless-level errors (command failure, I/O errors)

### Output formats

The `--format` flag controls stdout rendering:

- `log` (default) -- `[timestamp LEVEL] message`
- `jsonl` -- one JSON object per line with `ts`, `level`, `msg` fields

The gzip file always uses the timestamped log format regardless of `--format`.

## Installation

Build this revision with Rust 1.88 or newer and the Cap'n Proto compiler
(`capnp` on `PATH`). The default build uses it for binary run receipts.
Install from the checked-out release so the command and manual agree.

```bash
cargo install --locked --path .
bless --version
```

Add `--features mongodb` for database storage, `--features serve` for
network logging or `--features mongodb,serve` for both. To keep the
executable in the checkout, run `cargo build --release --locked` and use
`./target/release/bless`.

## Usage

Basic usage, wrapping a build command:

```bash
bless --label myproject -- make -j8
```

This creates `myproject_{uuid}.log.gz` with the full captured output.

Suppress timestamps on stdout (gzip file still has them):

```bash
bless --label myproject --no-timestamp -- make -j8
```

JSONL output for structured log processing:

```bash
bless --label myproject --format jsonl -- pytest -v
```

Custom output path:

```bash
bless --label build -o build_log.gz -- cargo build 2>&1
```

Stdout only (no gzip file):

```bash
bless -o - -- echo "just watching"
```

Split stdout and stderr into separate gzip files:

```bash
bless --label run --split -- ./simulation
# Produces run_{uuid}_stdout.log.gz and run_{uuid}_stderr.log.gz
```

HPC / Slurm runs with a log directory, typed Cap'n Proto receipt
(`schema/bless_receipt.capnp`), graceful `SIGTERM` forwarding, and
secret redaction:

```bash
mkdir -p receipts
bless --label train --dir logs/bless \
  --receipt receipts/train.capnp.bin \
  --term-grace-secs 30 \
  --redact-env AWS_SECRET_ACCESS_KEY \
  -- ./train.sh
bless receipt receipts/train.capnp.bin
bless receipt receipts/train.capnp.bin --json
bless verify receipts/train.capnp.bin --dir logs/bless
```

### Check and transfer a run

Give each attempt a fresh directory. The receipt records the exit status
and the compressed size and SHA-256 of each log. `verify` checks the local
files and `pack` writes those files and the original receipt to a new archive.

```bash
run=$(mktemp -d)
bless --label solve --dir "$run" --split --rotate-bytes 67108864 \
  --receipt "$run/solve.capnp.bin" -- ./solver
bless verify "$run/solve.capnp.bin" --json
bless pack "$run/solve.capnp.bin" -o "$run/solve.tar.gz"
bless verify --archive "$run/solve.tar.gz" --json
```

The receiver can check the archive in place, even after the capture
directory is gone. Use `--job-id`, `--run-uuid` and `--receipt-sha256` with values recorded
independently of the files. A successful check can describe a failed
command. Read `exit_code` in the result. Keep the archive private because
the receipt includes arguments and host details. The
[transfer guide](docs/orgmode/howto/verify-a-run.org) covers array jobs,
moved logs and the limits of a digest check.

### Keep notes with a run

`--meta` keeps literal `KEY=VALUE` notes in the private receipt. The shell
computes a value such as the Git revision before `bless` starts.

```bash
run=$(mktemp -d)
bless --dir "$run" --receipt "$run/run.bin" \
  --meta "revision=$(git describe --always --long --dirty --abbrev=40)" \
  --meta case=baseline -- ./solver
bless receipt "$run/run.bin" --annotations
```

Add `-i` to type notes at the terminal. A blank line starts the command, which
keeps its own standard input. Logs, `verify` summaries and exported events
leave the notes out. The [option reference](docs/orgmode/reference/cli.org)
lists the limits.

### Match a warning to a run

Use `--export-run-uuid` to pass a fresh `BLESS_RUN_UUID` to the child.
A program can attach it to a journal or syslog message while the job
runs. After the command exits, check the receipt and logs before
exporting one [OpenTelemetry log event](https://opentelemetry.io/docs/specs/otel/logs/data-model/).

```bash
run=$(mktemp -d)
bless --export-run-uuid --dir "$run" --receipt "$run/run.bin" -- ./solver
bless verify "$run/run.bin" --otlp
```

The last command writes an OTLP/HTTP JSON request to stdout. It opens
no network connection. A retry gets its own UUID. Exporting the same
receipt again preserves the event ID. Check the expected job, UUID
and receipt digest independently before relying on a match.

### Describe a run for a research archive

```bash
cd "$run"
bless verify run.bin --ro-crate --software-url https://github.com/example/solver \
  --software-version 1.4.2 > ro-crate-metadata.json
```

This makes the directory a [Process Run Crate](https://w3id.org/ro/wfrun/process/0.6)
with the command, its times and its outcome, and each log with its SHA-256. The
host, the job and your notes stay out. Use `--license` to say how others may use
the run.

### Query stored runs

List gzip files in the current directory (or `--dir DIR`) whose names look like
`{label}_{uuid}.log.gz` or the split `*_stdout.log.gz` /
`*_stderr.log.gz` pair. `<id>` is a full `run_uuid` or a unique prefix:

```bash
bless ls
bless --dir logs/bless ls
bless show 11111111
bless fetch 11111111-1111-1111-1111-111111111111
bless receipt receipts/train.capnp.bin
# writes {uuid}.log.gz; split runs write {uuid}_stdout.log.gz and
# {uuid}_stderr.log.gz. -o PATH names one file; -o - writes gzip bytes
# to stdout. Two matching streams with -o is an error.
```

With `--features mongodb`, the same subcommands take `--use-mongodb`
(and `--db` / `--collection`) to list, show, and fetch documents in
`bless.commands`. `fetch` writes the embedded `gzip_blob` or streams
the GridFS object:

```bash
MONGODB_URI="mongodb://localhost:27017/" bless ls --use-mongodb
MONGODB_URI="mongodb://localhost:27017/" bless show 11111111 --use-mongodb
MONGODB_URI="mongodb://localhost:27017/" bless fetch 11111111 --use-mongodb -o run.log.gz
```

### Serve mode (feature-gated)

When built with `--features serve`, `--serve`, `--remote`, and `--local`
are available.

Start a log aggregation server on loopback. The RPC transport uses plain
TCP. Keep the endpoint on a trusted connection.

```bash
bless --serve :9000
```

Stream logs from a run to a remote bless server. `:port` connects to
`127.0.0.1:port`:

```bash
bless --remote :9000 --label worker1 -- ./job.sh
```

Add `--local` to also write a local gzip alongside remote streaming:

```bash
bless --remote :9000 --local --label worker1 -- ./job.sh
```

Without `--local` (and without `-o`), `--remote` writes no local gzip.

Session data is stored under `$XDG_DATA_HOME/bless/sessions/` (or
`$HOME/.local/share/bless/sessions/`). If neither is set, the server
uses `.bless_sessions` in the working directory.

### MongoDB

Requires a build with `--features mongodb`. Store run output and metadata
in MongoDB:

```bash
MONGODB_URI="mongodb://localhost:27017/" bless --use-mongodb --label experiment -- ./run.sh
```

The gzip file the logger opened (not a reconstructed name), plus command
args, label, `run_uuid`, timestamps, and duration, are saved to the
`commands` collection in the `bless` database. Override with `--db` /
`--collection` or `MONGODB_DB` / `MONGODB_COLLECTION`. `--use-mongodb`
with `-o -` is an error: there is no gzip to upload. Every document has
`stream`: `""` for a combined run, `stdout` or `stderr` when `--split`
writes two documents that share `run_uuid`. Without `--split`, the
persisted gzip is the full combined archive (TRACE, DEBUG, INFO, WARN,
ERROR), same as a local file. Blobs larger than 15 MiB go
to GridFS automatically; `--force-gridfs` uploads smaller blobs the same
way.

Start a local `mongod`, then:

```bash
mongod --dbpath $(pwd)/data/database
MONGODB_URI="mongodb://localhost:27017/" bless --use-mongodb -- $CMD_TO_RUN
```

Inspect results with `npx mongosh`:

```bash
npx mongosh
use bless
# Show all entries
db.commands.find()
# Suppress blob data
db.commands.find({}, { gzip_blob: 0 })
```

#### Extracting run output

Prefer the built-in query command (requires `--features mongodb`):

```bash
MONGODB_URI="mongodb://localhost:27017/" bless fetch <uuid-or-prefix> --use-mongodb -o run.log.gz
```

A helper script also writes the stored gzip to a file. Documents with
`storage=gridfs` or `gzip_blob_id` are streamed from GridFS; otherwise the
embedded `gzip_blob` Binary is used:

```bash
python scripts/get_db_gzip.py --db-name bless --collection-name commands --query-field args --query-value orca.inp
```

## Development

```bash
cargo test --locked --features mongodb,serve
```

This command builds the [manual](https://bless.rgoswami.me/) into `docs/build/`:

```bash
pixi run -e docs docbld
```

[CONTRIBUTING.md](CONTRIBUTING.md) describes a change, and the [shared guide](https://github.com/stackhands/.github/blob/main/RELEASING.md) a release.
[CHANGELOG.md](CHANGELOG.md) lists the changes.

## License

MIT. However, this is an academic resource, so **please cite** as much as
possible via:

- [10.5281/zenodo.18912525](https://doi.org/10.5281/zenodo.18912525) (concept DOI; v0.2.0 is [10.5281/zenodo.18912526](https://doi.org/10.5281/zenodo.18912526))
