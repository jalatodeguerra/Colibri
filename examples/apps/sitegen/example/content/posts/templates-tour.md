---
title: A tour of the templates
date: 2026-02-02
tags: [tools, web]
---
Templates use `{{ name }}` for values and `{% for x in list %}` for loops.

```html
<ul>
{% for p in posts %}<li>{{ p.title }}</li>
{% end %}</ul>
```

Layouts wrap a page and partials are included by name.
