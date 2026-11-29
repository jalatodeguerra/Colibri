# sitegen

A static site generator written in Colibri. It turns a folder of Markdown pages with front
matter into a site: pages, an index, one page per tag, an Atom feed, and copied assets. It
rebuilds only what changed, and has a preview server that rebuilds when you save.

```
colibri run -- build [--src DIR] [--out DIR] [--drafts] [--force] [-v]
colibri run -- clean [--src DIR] [--out DIR] [--force]
colibri run -- serve [--src DIR] [--port N] [--host ADDR] [--drafts]
colibri run -- gen   [--src DIR] [--count N]
```

Run these inside this folder.

## A site folder

```
site.toml        title, base_url, description, author, feed_limit, ... (all optional)
content/         .md pages; a page with a `date` is a post
templates/       page.html post.html index.html tag.html tags.html, and any layouts and partials
static/          copied as they are
```

`example/` is a site with ten pages (eight posts, two pages and a draft).

### Front matter

```
---
title: Hello, world      (default: first heading, then the file name)
date: 2026-01-05         (YYYY-MM-DD; makes the page a post)
tags: [intro, meta]
draft: true              (skipped unless --drafts)
layout: wide             (default: post for posts, page for pages)
summary: One line.       (default: the start of the text)
slug: other-name         (changes the last part of the address)
---
```

Any other key is passed to the templates as `page.<key>`.

### Templates

```
{{ page.title }}                 escaped value;  {{ content | raw }}  unescaped
{{ x | upper }} {{ page.date | date:"%B %-d, %Y" }}      filters: raw upper lower date
{% for p in posts %} {{ p.title }} {{ loop.index }} {% end %}
{% if page.draft %} ... {% else %} ... {% end %}        also: not x, a == "text", a != b
{% include "partials/head" %}    another template, same variables
{% layout "base" %}              wrap this template's output as `content` of `base`
{# comment #}
```

A name that does not exist is an error with the template and line, never an empty string.
Variables: `site.*` (title, base_url, description, author, post_count), `posts`, `pages`
(undated pages, for menus), `tags` (name, slug, url, count), `page.*` (title, date, url,
summary, tags, reading_minutes, your own keys), `content`; the tag template gets `tag.*` and
`tag_posts`.

### Markdown

Headings (`#` to `######`, with an `id`), paragraphs, `*em*`, `**strong**`, `` `code` ``,
`[links](url)`, `![images](src)`, fenced code blocks, bullet and numbered lists (nested by
indentation), block quotes and `---` rules. Raw HTML in the text is escaped.

## Incremental rebuilds

Each output file has a fingerprint (a SHA-256 of everything it depends on) stored in
`<out>/.sitegen-state`. A page depends on its own source, the templates, the settings and the
titles, dates and tags of all pages; the index, tag pages and feed also depend on the posts
they list. Only outputs whose fingerprint changed (or whose file is missing) are written, and
files a build no longer makes are deleted, with their empty folders. Static files are
fingerprinted by size and modification time, so a big asset is never read to see that it did
not change. `--force` rewrites everything. `clean` refuses to delete a folder with no state
file unless `--force` is given.

## Sample run

```
$ colibri run -- build --src example
built 10 pages, 8 posts, 7 tags: 22 written, 0 unchanged, 0 removed, 2 static files (0.02s)
$ colibri run -- build --src example
built 10 pages, 8 posts, 7 tags: 0 written, 22 unchanged, 0 removed, 2 static files (0.01s)
$ colibri run -- serve --src example --port 8080
built 10 pages, 22 written
serving at http://127.0.0.1:8080/ (Ctrl-C to stop)
rebuilt: 1 written, 21 unchanged, 0 removed (0.00s)
```

`serve` serves the output folder, adds a small script to each HTML page that reloads it after
a rebuild, answers 301 for a folder without its slash and 404 (or your `404.html`), and refuses
paths with `..`. It polls the source folders every 0.5 seconds (`--interval MS`).

## Measurements

`gen --count 200` writes 200 made-up posts of about 1.5 KB each to an example copy (210 pages,
230 output files). On a 4-core shared box:

| run | time |
|-----|------|
| cold build (`--force`) | 0.44 s |
| nothing changed | 0.08 s |
| one post body edited (5 files written) | 0.35 s |
| a title edited (everything rebuilt) | 0.6 s |

## Layout

- `main.colibri`: the command line.
- `site/markdown.colibri`, `site/frontmatter.colibri`, `site/template.colibri`: the three languages.
- `site/content.colibri`, `site/context.colibri`, `site/config.colibri`: pages, template variables, settings.
- `site/builder.colibri`, `site/feed.colibri`, `site/serve.colibri`, `site/gen.colibri`: the build, the feed, the server, test data.
- `site/*_test.colibri`: 76 tests (`colibri test`); `site/fixture.colibri` makes throwaway sites on disk for them.
