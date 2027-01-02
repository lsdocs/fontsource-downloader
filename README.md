# fontsource-downloader

[![CI][ci-badge]][ci-link]
[![docs.rs][docs-badge]][docs-link]
[![Crates.io][crates-io-badge]][crates-io-link]
[![PyPI][pypi-badge]][pypi-link]

A library to download (and cache) fonts with [fontsource] REST API.

## Library Features

- Download a batch of fonts per family (based on the given query).
- Asynchronous downloads with true parallelism.
- Generate CSS `@font-face` rules. Both CDN URLs and self-hosting (relative path)
  URLs are supported. Self-hosted font files can be optionally copied from cache
  to a given destination directory.
- Get a whole font family at a fixed version: a stylesheet, the files that it
  names, and the font's license.
- Caching enabled (with option to customize cache root dir)
  for both metadata and font files.
- Minimal debug logs (when enabled).

Fontsource has `woff2` files only. The library makes a `ttf` file from that, if
one is requested.

Rust consumers run the client on a tokio runtime with IO and time enabled
(`enable_all()`), and get to choose their desired TLS backend. Only the required
features of the reqwest crate are enabled.

## Examples

### Python

```python
import asyncio # the only supported async runtime in python
from pathlib import Path
# configure logging before importing this library
from fontsource_downloader import (
  FontQuery, FontSourceClient, Weight
)

client = FontSourceClient()
query = FontQuery(
    family="Roboto",
    weights=[Weight(400)],
)
font_files: list[Path] = await client.download_font(query)
# do what you want with the cached font files ...
```

### Rust

```rust,no_run
use std::path::PathBuf;
use fontsource_downloader::{
    FontQuery, FontSourceClient, QueryBuilder, Weight,
};

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let client = FontSourceClient::new().unwrap();
    let query: FontQuery = QueryBuilder::new("Roboto")
        .with_weight(Weight::from(400))
        .build();
    let font_files: Vec<PathBuf> = client
        .download_font(&query)
        .await
        .unwrap();
    // do what you want with the cached font files ...
}
```

To self-host a whole font family, of a version that never changes:

```rust,no_run
use fontsource_downloader::FontSourceClient;

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let client = FontSourceClient::new().unwrap();
    // With `inter.css`, `files/` and `LICENSE`.
    let directory = client.whole_font("Inter", "6.0.3").await.unwrap();
}
```

This is the variable font, if the family has one. `whole_static_font()` never gets it, but
the regular and bold weights (if the family has them) as files of their own, for programs
that cannot use a variable font. `woff2_to_ttf()` converts the files for programs that do not read `woff2`.

[fontsource]: https://fontsource.org/docs/api/introduction
[ci-badge]: https://github.com/lsdocs/fontsource-downloader/actions/workflows/ci.yml/badge.svg
[ci-link]: https://github.com/lsdocs/fontsource-downloader/actions/workflows/ci.yml
[docs-badge]: https://img.shields.io/docsrs/fontsource_downloader
[docs-link]: https://docs.rs/fontsource_downloader
[crates-io-badge]: https://img.shields.io/crates/v/fontsource_downloader
[crates-io-link]: https://crates.io/crates/fontsource_downloader
[pypi-badge]: https://img.shields.io/pypi/v/fontsource-downloader
[pypi-link]:https://pypi.org/project/fontsource-downloader
