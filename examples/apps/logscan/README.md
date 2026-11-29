# logscan

A log analyser for the command line, written in Colibri. It reads web-server access logs
(Combined Log Format, with nginx's request time as an optional last field) and JSON-lines
application logs, plain or gzip-compressed, from files or standard input, and reports on them.

- **Formats**: detected line by line (`{` first means JSON), so one run can mix both.
  JSON lines are read by the usual field names (`time`/`timestamp`/`ts`, `level`/`lvl`/`severity`,
  `msg`/`message`, `path`/`url`, `status`, `ip`, `latency_ms`/`duration_ms`, `duration` in
  seconds, ...); times are ISO 8601 or Unix seconds or milliseconds.
- **Input**: plain files, gzip files (recognised by content, not by name; uses the `gzip`
  module), several files at once, and `-` or nothing for standard input (plain or gzip).
- **Filters** (all must match): `--from`, `--to` (time range, UTC), `--status 5xx,404,400-499`,
  `--path REGEX`, `--level warn,error`, `--min-level warn`.
- **Reports**: `summary` (requests, errors, error rate, bytes, first and last time), `status`
  (histogram), `latency` (p50, p90, p99, min, mean, max), `paths` (top N), `ips` (top N),
  `rate` (per minute or per hour), `levels`. Choose with `--report`, `--by minute|hour`, `--top`.
- **Output**: `-o table` (default), `json` (`--pretty` to indent) or `csv`.
- **Follow**: `--follow` tails a growing file like `tail -f`, printing the lines that match the
  filters (or, with `--report`, a refreshed report every `--interval` seconds). It keeps a
  half-written last line until its newline arrives and starts over when the file is truncated.
- **Parallelism**: large inputs are cut at line boundaries and scanned on worker threads
  (`--jobs N`, default one for each core, `1` for none). See [Measurements](#measurements).
- **Diagnostics** go to standard error through the standard `log` module: warnings by default
  (skipped lines), `-v` for progress and debug, `-q` for errors only; `COLIBRI_LOG=debug,time`
  also works.

Exit status: 0 done, 1 an input could not be read, 2 bad arguments.

## Run it

From this folder (the arguments after `--` go to the program):

```sh
colibri run . -- samples/access.log --report summary,status,latency
colibri run . -- samples/access.log.gz --status 5xx --report paths,rate --by minute
colibri run . -- samples/app.jsonl --level warn,error,fatal -o json --pretty
cat samples/access.log | colibri run . -- --path '^/api' --top 5
colibri run . -- --follow /var/log/nginx/access.log --status 5xx
colibri run . -- --help
```

Or build one executable once and use it anywhere: `colibri build . -o logscan`.

Make bigger test data with the built-in generator (same seed, same lines; `.gz` writes gzip):

```sh
colibri run . -- gen /tmp/big.log --lines 100000
colibri run . -- gen /tmp/big.jsonl --lines 100000 --format json
```

## Sample run

```console
$ colibri run . -- samples/access.log --report summary,status,latency --top 3
[WARN] lines did not match any format and were skipped count=1
[WARN] unparsed line line="this line is not a log line"
== Summary ==
metric                         value
--------------  --------------------
requests                          62
errors                             6
error_rate_pct                  9.68
bytes                         243540
first           2023-11-14T22:13:20Z
last            2023-11-15T00:01:06Z
filtered_out                       0
unparsed_lines                     1

== Status codes ==
status  count   pct
------  -----  ----
   200     40  64.5  ########################
   301      3   4.8  ##
   304      4   6.5  ###
   403      3   4.8  ##
   404      5   8.1  ###
   408      1   1.6  #
   500      4   6.5  ###
   502      1   1.6  #
   503      1   1.6  #

== Latency ==
metric     value
-------  -------
count         61
min_ms      5.00
mean_ms   101.49
p50_ms     26.00
p90_ms    172.00
p99_ms   1812.00
max_ms   1812.00
```

```console
$ colibri run . -- samples/app.jsonl --level warn,error,fatal --report summary,levels -o json
{"summary":{"requests":9,"errors":4,"error_rate_pct":44.44,"bytes":25807,"first":"2023-11-14T22:13:28Z","last":"2023-11-15T00:01:40Z","filtered_out":33,"unparsed_lines":0},"levels":[{"level":"warn","count":5,"pct":55.6},{"level":"error","count":3,"pct":33.3},{"level":"fatal","count":1,"pct":11.1}]}
```

CSV with several reports writes one block for each, separated by a blank line, each with a
leading `report` column; one report is plain CSV.

## Rules worth knowing

- **Error rate**: the share of entries that are errors. An entry with a status is an error when
  the status is 5xx; one without (an application log) when its level is `error` or `fatal`.
- **Levels** of access-log lines come from the status: 5xx `error`, 4xx `warn`, else `info`.
  JSON levels are folded onto debug, info, warn, error, fatal (`warning`, `err`, `critical`...).
- **Percentiles** are nearest-rank over the lines that have a latency; a combined line has one
  only when it ends with the request time in seconds (nginx `$request_time`).
- **Paths** are counted without their query string unless `--keep-query` is given.
- A status filter drops lines that have no status.
- Times are UTC everywhere. `--to` is exclusive.
- Lines that fit no format are counted (`unparsed_lines`) and the first three are shown as
  warnings; they never stop the run.
- Whole inputs are read into memory (a gzip input is limited to 256 MiB once decompressed by
  the `gzip` module).
- `--follow` handles truncation (`copytruncate`-style rotation) and a file that disappears for a
  moment. It cannot notice a file that was renamed and replaced by a new one of greater size.

## Layout

| File | What it holds |
|------|---------------|
| `main.colibri` | wiring: `main`, running a scan, a follow, or `gen` |
| `cli.colibri` | the usage text, option validation, `Options` |
| `parse.colibri` | Combined Log Format and JSON-lines parsing, time parsing |
| `filter.colibri` | `Filter` (plain data) and `Matcher` (compiled path pattern) |
| `scan.colibri` | reading plain and gzip sources, chunking, worker threads |
| `stats.colibri` | `Acc`, the mergeable totals; percentiles; top-N |
| `report.colibri` | `Acc` to sections of typed cells |
| `output.colibri` | table, JSON and CSV writers |
| `follow.colibri` | the tailing loop |
| `gen.colibri` | the sample generator |
| `model.colibri` | `Entry` and the level rules |
| `bench_test.colibri` | the 100k-line measurement (a small run by default, see below) |

Tests live beside the code (`colibri test`); `colibri check` and `colibri fmt --check` are clean.

## Measurements

100000 lines made by `gen` (11 MB combined, 16 MB JSON), on a 4-core box shared with other
jobs, wall time of `colibri run . -- ...` including the check of the program (about 30 ms):

| Input | `--jobs 1` | `--jobs 4` |
|-------|-----------:|-----------:|
| combined, plain | 1.5 s | 0.7 s |
| combined, gzip (1.3 MB) | 1.7 s | 0.5 s |
| JSON lines, plain | 3.2 s | 1.1 s |
| both files together | 4.6 s | 1.7 s |

Threads help: about 2.2x to 3x with four jobs on four cores. The part that cannot be spread is
reading the file and merging the results, which is small. A scan that filters most lines out
(`--status 5xx --path '^/api'`) takes 0.4 s, since counting is part of the work. The
generator makes 100000 lines in about 1 s.

`colibri test` runs the whole suite in about a second, with a small version (4000 lines) of the
bench test. `LOGSCAN_BENCH=1 colibri test --filter bench_test --nocapture` makes and scans 100000
lines of each format on four threads and prints the times (a few seconds).
