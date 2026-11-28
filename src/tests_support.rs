//! Shared helpers used by in-module test suites.

/// Captures everything written to the global output sink while `f` runs,
/// returning the combined text (stdout and stderr interleaved).
pub fn capture_stdout<F: FnOnce()>(f: F) -> String {
    use std::sync::{Arc, Mutex};

    struct Sink(Mutex<Vec<(String, bool)>>);

    impl crate::output::OutputSink for Sink {
        fn write(&self, text: &str, is_err: bool) {
            self.0.lock().unwrap().push((text.to_string(), is_err));
        }

        fn flush(&self) {}
    }

    colored::control::set_override(false);
    let sink = Arc::new(Sink(Mutex::new(Vec::new())));
    crate::output::set_output_sink(sink.clone());
    f();
    crate::output::clear_output_sink();
    colored::control::unset_override();

    let guard = sink.0.lock().unwrap();
    let text = guard
        .iter()
        .map(|(line, _)| line.as_str())
        .collect::<Vec<_>>()
        .join("");
    drop(guard);
    text
}

/// Makes requests to the local test servers bypass any configured HTTP proxy.
pub fn bypass_proxy_for_localhost() {
    std::env::set_var("NO_PROXY", "127.0.0.1,localhost");
    std::env::set_var("no_proxy", "127.0.0.1,localhost");
}

/// Serves `app` on an ephemeral localhost port and returns its base URL
/// (`http://127.0.0.1:<port>`). Also bypasses the proxy for localhost.
pub async fn spawn_test_server(app: axum::Router) -> String {
    bypass_proxy_for_localhost();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind test server");
    let addr = listener.local_addr().expect("local addr");
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve test server");
    });
    format!("http://{}", addr)
}

/// Text chunks recorded by a streaming callback.
pub type CollectedText = std::sync::Arc<std::sync::Mutex<Vec<String>>>;

/// A streaming `on_content` callback that records every chunk it receives.
pub fn collected_text() -> (
    CollectedText,
    std::sync::Arc<dyn Fn(String) + Send + Sync + 'static>,
) {
    let chunks = CollectedText::default();
    let sink = std::sync::Arc::clone(&chunks);
    let callback = std::sync::Arc::new(move |text: String| {
        sink.lock().expect("sink lock").push(text);
    });
    (chunks, callback)
}
