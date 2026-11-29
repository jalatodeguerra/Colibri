# linkbox

A bookmark manager as a small web service: a JSON REST API and a plain HTML page over a SQLite
file, with tags, search, pagination, an API token for writes, request logging and a graceful
stop. About 1,300 lines of Colibri, plus tests.

It uses the `sqlite` package of this repository (`../../../packages/sqlite`, a path dependency, named
in `allow-rust` of `colibri.toml` because it has Rust bindings), so the first `colibri run`,
`test` or `build` compiles the project runner with cargo (a few minutes, then cached). You need
Rust for that.

## Run it

```console
$ export LINKBOX_TOKEN=change-me-please
$ colibri run . -- --listen 127.0.0.1:8080 --db linkbox.db
2026-11-29T09:33:38.964Z [INFO] listening addr=127.0.0.1:8080 db=linkbox.db
linkbox listening on http://127.0.0.1:8080
$ colibri run seed.colibri -- --url http://127.0.0.1:8080     # loads sample/links.json
12 added, 0 already there
```

Settings come from a flag, else the environment, else a default (`colibri run . -- --help`):

| Flag | Variable | Default |
|------|----------|---------|
| `--listen HOST:PORT` | `LINKBOX_LISTEN` | `127.0.0.1:8080` (port 0 picks a free one) |
| `--db PATH` | `LINKBOX_DB` | `linkbox.db` (`:memory:` is allowed) |
| `--token TEXT` | `LINKBOX_TOKEN` | none, and at least 8 characters are required |
| `--base-url URL` | `LINKBOX_BASE_URL` | none; the public address, checked with `url.parse`, put in `Location` and `next` |
| `--log-level` | `LINKBOX_LOG_LEVEL` | `info` |
| `--max-limit N` | `LINKBOX_MAX_LIMIT` | `100`, the largest page |
| `--grace SECONDS` | `LINKBOX_GRACE` | `5`, what requests in flight get at shutdown |

## The API

Writes (`POST`, `PUT`, `PATCH`, `DELETE`) need the token in `X-API-Token` (or
`Authorization: Bearer TOKEN`): 401 when it is missing, 403 when it is wrong. Reads are open.
Bodies are JSON with `Content-Type: application/json` and at most 64 KiB. Every error, the
router's 404 and 405 included, is `{"error": {"status": 422, "message": "...", "field": "url"}}`.

| Route | What it does |
|-------|--------------|
| `GET /api/links?tag=a&tag=b&q=text&limit=20&offset=0` | a page, newest first: `{items, total, limit, offset, next}`. Every `tag` must match; `q` looks in title, url and note, ignoring case |
| `POST /api/links` | `{"url", "title"?, "note"?, "tags"?}` gives 201 with a `Location`; 409 if the url is saved already |
| `GET /api/links/:id` | one link, or 404 |
| `PUT /api/links/:id` | replaces the link |
| `PATCH /api/links/:id` | changes the fields that are sent |
| `DELETE /api/links/:id` | 204, or 404 |
| `GET /api/tags` | every tag with its number of links |
| `GET /healthz` | `{"status":"ok","links":12,"schema":3}` |
| `POST /api/admin/shutdown` | stops the server: requests in flight finish, the database is closed, the process ends with 0 |
| `GET /` | the HTML page, with the same `tag`, `q`, `limit` and `offset` |

A url must be `http` or `https` with a host (it is stored in its normal form, so `HTTPS://Example.COM/`
and `https://example.com/` are the same link). Tags are lower case, made of `a-z 0-9 - _ . : + #`, at
most 10 for a link. A missing title becomes the host. Wrong input is 400 when the JSON does not
have the right shape and 422 when a value is not acceptable.

```console
$ curl -s -X POST localhost:8080/api/links -H "X-API-Token: $LINKBOX_TOKEN" \
    -H 'Content-Type: application/json' -d '{"url": "https://sqlite.org", "tags": ["db"]}'
{"id":13,"url":"https://sqlite.org","title":"sqlite.org","note":"","tags":["db"],...}
$ curl -s 'localhost:8080/api/links?tag=web&limit=1'
{"items":[{"id":7,...}],"total":3,"limit":1,"offset":0,"next":"/api/links?tag=web&limit=1&offset=1"}
```

## How it is built

| File | What it holds |
|------|---------------|
| `main.colibri` | reads the settings and calls `service.run` |
| `config.colibri` | flags, environment, validation (`url.parse` for the base address) |
| `model.colibri` | `Link` and the rules for urls, tags, titles and paging |
| `migrations.colibri` | the `schema_version` table and the numbered migrations, each in a transaction |
| `store.colibri` | every SQL statement; creates, replaces and deletes run in transactions |
| `api.colibri` | the handlers, token check, JSON in and out |
| `page.colibri` | the HTML page (everything is escaped) |
| `service.colibri` | routes, the middleware (request id, timing, `log`, errors as JSON), `run` |
| `bench.colibri` | the load test |
| `seed.colibri`, `sample/links.json` | loads twelve sample links into a running server |
| `*_test.colibri`, `testutil.colibri` | tests |

Logging is one line for each request through `log`, as `key=value` fields on standard error
(status 5xx is `ERROR`, 4xx `WARN`).

Shutdown: Ctrl-C or `SIGTERM` stops the server cleanly (requests in flight get `--grace` seconds,
then the database is closed and the process ends with 0). `POST /api/admin/shutdown` with the
token does the same from a script or a test.

## Tests

```console
$ colibri test
...
52 passed, 0 failed
```

The model, config and migration rules are tested on their own; `store_test` runs the database
layer on a file in a temporary folder; `api_test` calls the whole handler (router, middleware,
handlers, an in-memory database) with `httpd.test_request`; `e2e_test` starts the real server on
port 0 and drives it with `http.request`, ending with the shutdown route.

## Measurements

`colibri run bench.colibri` starts a server on a free port in the same process and drives it with
the std HTTP client (a new connection for each request). On the machine this was written on
(4 shared cores, release runner):

```text
1000 x GET one link                 1000 requests 0.737s 1356 req/s p50 0.70ms p99 1.42ms
1000 x GET list, 20 items           1000 requests 2.088s 479 req/s p50 2.02ms p99 3.33ms
1000 x GET list, text search        1000 requests 1.202s 832 req/s p50 1.14ms p99 2.38ms
100 x GET html page                  100 requests 0.226s 442 req/s p50 2.17ms p99 4.22ms
1000 x POST create                  1000 requests 1.149s 871 req/s p50 1.07ms p99 2.73ms
1000 x PATCH                        1000 requests 1.226s 816 req/s p50 1.11ms p99 3.82ms
20 clients x 50 GET list            1000 requests 2.117s 472 req/s p50 38.31ms p99 75.70ms
20 clients x 50 mixed read/write    1000 requests 0.393s 2544 req/s p50 6.67ms p99 17.12ms
```

To measure a server that is a process of its own, run it, then
`colibri run bench.colibri -- --url http://127.0.0.1:8080 --token TOKEN` (it writes about 4,000 links).
Against a `colibri build` executable as the server the numbers are the same within noise (1205 req/s
for the first line, 908 req/s for the creates, and 446 req/s with 20 concurrent clients, 49 ms p50:
the server answers one request at a time, so concurrent clients queue).
