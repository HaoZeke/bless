@0xc44a417484848b35;

# Canonical on-disk receipt schema for `bless --receipt PATH`.
#
# Evolution rules (CAPNP-01):
# - Never renumber, delete, or change the wire type of existing ordinals.
# - Append optional fields only at the end of structs.
# - Keep `unset @0` as the zero value on every enum so uninitialized
#   data is rejected by readers.

const receiptSchemaVersion :UInt32 = 1;

enum StreamKind {
  unset @0;
  combined @1;
  stdout @2;
  stderr @3;
}

struct LogArtifact {
  stream @0 :StreamKind;
  path @1 :Text;
  sizeBytes @2 :UInt64;
  # Raw 32-byte FIPS 180-4 SHA-256 digest of the finalized gzip file.
  sha256 @3 :Data;
}

struct SlurmMeta {
  jobId @0 :Text;
  arrayJobId @1 :Text;
  arrayTaskId @2 :Text;
  stepId @3 :Text;
  jobName @4 :Text;
  partition @5 :Text;
  nodelist @6 :Text;
  cpusPerTask @7 :Text;
  memPerNode @8 :Text;
  clusterName @9 :Text;
}

# One literal note from the operator. Keys are unique within a receipt.
struct Annotation {
  key @0 :Text;
  value @1 :Text;
}

struct RunReceipt {
  schemaVersion @0 :UInt32;
  runUuid @1 :Text;
  label @2 :Text;
  command @3 :Text;
  args @4 :List(Text);
  hostname @5 :Text;
  startedAt @6 :Text;
  finishedAt @7 :Text;
  durationMs @8 :UInt64;
  exitCode @9 :UInt8;
  # POSIX signal number that terminated the child (0 when hasSignal is false).
  hasSignal @10 :Bool;
  signal @11 :UInt32;
  # Peak resident set size of reaped child processes in KiB (Unix getrusage).
  hasMaxRssKib @12 :Bool;
  maxRssKib @13 :UInt64;
  # True when bless forwarded SIGINT or SIGTERM to the child process group.
  signaledByBless @14 :Bool;
  # Present when at least one SLURM_* environment variable was set.
  slurm @15 :SlurmMeta;
  # Finalized gzip log files written during the run (empty for `-o -`).
  logs @16 :List(LogArtifact);
  # Variable names (never values) stripped from child environment.
  scrubbedEnv @17 :List(Text);
  # Variable names (never values) redacted from captured logs and receipt args.
  redactedEnv @18 :List(Text);
  # Private claims by the operator, absent when none were given. Summaries and
  # exported events leave them out, and they never identify a run.
  annotations @19 :List(Annotation);
}
