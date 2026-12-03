//! One transport, several threads at once: the shape `BatchedJudge`'s
//! concurrency window calls it in, on one shared engine and runtime.

mod common;

use std::sync::Arc;

use common::{payload, MockServer, Step, JUDGE_RESPONSE, KEY, PATIENCE};
use sag2::Transport;
use sag2_http::HttpTransport;

#[test]
fn one_transport_serves_several_threads_at_once() {
    let server = MockServer::start();
    for _ in 0..3 {
        server.push(Step::respond(200, JUDGE_RESPONSE));
    }
    let transport = Arc::new(HttpTransport::new(&server.url(), KEY, PATIENCE).expect("transport"));

    let mut handles = Vec::new();
    for _ in 0..3 {
        let transport = Arc::clone(&transport);
        handles.push(std::thread::spawn(move || {
            transport.request(&payload()).map(|response| response.model)
        }));
    }
    for handle in handles {
        let model = handle
            .join()
            .expect("the request thread")
            .expect("a response");
        assert_eq!(model, "jev-1");
    }
    assert_eq!(server.requests().len(), 3);
}
