# cyper-axum

An `axum` adapter runs on `compio`.

## Features

* `dispatcher`: Serve connections on Compio dispatcher workers with `cyper_axum::dispatch`.
* `ws`: WebSocket support

## Usage

```
cargo add cyper-axum
```
For WebSocket support:
```
cargo add cyper-axum --features ws
```

Example:
```rust
use axum::{Router, routing::get};

let router = Router::new().route("/", get(|| async { "Hello, World!" }));

let listener = compio::net::TcpListener::bind("0.0.0.0:0").await.unwrap();
cyper_axum::serve(listener, router).await.unwrap();
```

With the `dispatcher` feature, use `cyper_axum::dispatch(listener, router)` to
keep accepting on the current runtime and serve each connection on a worker.
Use `.with_pool(pool)` to supply a dispatcher instead of creating one.
