# sag2-http

The HTTP side of the SAG2 judge. `HttpTransport` posts a judge payload to a JEV
endpoint with the retry loop of the reference's `JevClient.request`
(`sag2.py:782-815`): a 499 is retried without limit, 408, 429, 500, 502, 503,
504 and connection failures share a budget of three limited retries, and a
`Cancel` channel stops the loop in flight or in a delay. `RequestJournal` keeps
what every attempt and every successful response looked like, under the digest
of the request, as the reference's journal does (`model_api.py:39-134`), and
`ReplayTransport` answers from such a journal without sending anything.
`JudgeConfig` reads the `JEV_*` variables the reference's benchmark reads
(`run_sag2_benchmark.py:536-541`) and builds the `sag2::BatchedJudge` over the
transport. `request` blocks on a tokio runtime the transport owns: call it from
a plain thread or a blocking task, never from an async context.

```rust
let config = sag2_http::JudgeConfig::from_env(timeout)?;
let judge = config.judge()?; // a `sag2::BatchedJudge` over `HttpTransport`
let result = sag2::search(&index, &judge, "query", &options)?;
```

HTTP goes through `reqwest` with `rustls-tls` and no default features:
HTTP/1.1 over rustls (ring, the Mozilla roots) — no OpenSSL, no HTTP/2, no
system proxy. Run the tests with `cargo +1.100.0 test --locked -p sag2-http`.

Part of <https://github.com/brianmiller123/sag2-rs>. MIT licensed.
