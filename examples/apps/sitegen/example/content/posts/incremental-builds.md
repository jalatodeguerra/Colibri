---
title: Incremental builds
date: 2026-02-16
tags: [tools, build]
---
Every output has a fingerprint: a hash of everything it depends on.

1. Read the sources.
2. Compare each fingerprint with the last build.
3. Write only what differs.

Nested lists work too:

- outer
  - inner one
  - inner two
- outer again
