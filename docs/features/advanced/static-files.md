---
title: Static Files
description: Efficient static file serving in Cello Framework
---

# Static Files

Cello serves static files directly from Rust: MIME types, `Cache-Control`,
ETag / `If-None-Match`, `Last-Modified` / `If-Modified-Since`, precompressed
`.gz` / `.br` variants, and path-traversal protection. Large files are
streamed from disk.

---

## Quick Start

```python
from cello import App, StaticFilesConfig

app = App()

# Serve files from ./public at /static/*
app.enable_static_files(StaticFilesConfig("./public", prefix="/static"))
```

A file at `./public/css/style.css` is then served at
`http://localhost:8000/static/css/style.css`.

---

## `StaticFilesConfig`

```python
StaticFilesConfig(
    root,                      # directory on disk (required)
    prefix="/static",          # URL prefix
    index_file="index.html",   # served for directory requests; "" disables
    enable_etag=True,          # ETag + If-None-Match → 304
    enable_last_modified=True, # accepted; Last-Modified is always sent
    cache_control=None,        # "30d" / "1h" / "3600" or a full header value
    directory_listing=False,   # HTML listing for directories without an index
)
```

| Parameter | Default | Description |
|-----------|---------|-------------|
| `root` | — | Directory containing the files |
| `prefix` | `"/static"` | URL prefix (`"/"` serves from the site root) |
| `index_file` | `"index.html"` | Index for directory URLs; an empty string disables it |
| `enable_etag` | `True` | Strong ETags (distinct per encoding) and 304 answers |
| `cache_control` | `None` (1 day, public) | Shorthand duration (`"1y"`, `"30d"`, `"1h"`, `"600"`) or a literal header value such as `"no-cache"` |
| `directory_listing` | `False` | Directory listing pages (hidden files are left out) |

```python
# Long-lived, fingerprinted assets
app.enable_static_files(StaticFilesConfig("./dist", prefix="/assets", cache_control="1y"))

# Always revalidate
app.enable_static_files(StaticFilesConfig("./public", prefix="/", cache_control="no-cache"))
```

---

## Behaviour

- **GET and HEAD only.** Paths under the prefix that are not routes are served
  by the static handler; a registered route with the same path wins.
- **Security.** `..`, encoded traversal and `%00` are refused; the resolved
  file (after following symlinks) must stay inside `root`. Dotfiles and
  hidden path components (`.env`, `.git/...`) are never served, also when a
  symlink inside `root` points at them. SVG files get a sandboxing
  `Content-Security-Policy`.
- **Precompressed files.** With `Accept-Encoding: br` or `gzip`, a sibling
  `file.br` / `file.gz` is served with `Content-Encoding` and `Vary:
  Accept-Encoding`. Each encoding has its own ETag.
- **Conditional requests.** `If-None-Match` (`*`, lists, weak tags) and
  `If-Modified-Since` produce `304 Not Modified`, keeping `Cache-Control`,
  `Vary` and `Last-Modified`.
- **Middleware.** Static responses still pass through the `after` hooks
  (security headers, CORS, compression). Authentication middleware runs
  before them, so protected prefixes stay protected.

---

## Multiple directories

Call `enable_static_files` once per mount:

```python
app.enable_static_files(StaticFilesConfig("./public", prefix="/static"))
app.enable_static_files(StaticFilesConfig("./uploads", prefix="/media", cache_control="1h"))
```
