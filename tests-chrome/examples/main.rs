//! Example coverage against real headless Chrome. See tests-chrome/examples/README.md.
// Shared helpers are used by some groups and not others.
#![allow(dead_code)]

// Browser control, HTTP, media and network fixtures come from the pinned rtc
// checkout, with the page helpers they embed.
#[path = "../../rtc/tests-chrome/examples/cdp.rs"]
mod cdp;
#[path = "../../rtc/tests-chrome/chrome_bin.rs"]
mod chrome_bin;
mod flows;
#[path = "../../rtc/tests-chrome/examples/http.rs"]
mod http;
#[path = "../../rtc/tests-chrome/examples/media.rs"]
mod media;
#[path = "../../rtc/tests-chrome/examples/net.rs"]
mod net;
mod process;

/// Declare a browser-driven example case with its own deadline.
macro_rules! example_test {
    ($case:ident, $seconds:expr, $body:expr) => {
        #[tokio::test]
        #[ignore = "requires Google Chrome"]
        async fn $case() -> anyhow::Result<()> {
            tokio::time::timeout(std::time::Duration::from_secs($seconds), $body)
                .await
                .map_err(|_| {
                    anyhow::anyhow!("{} exceeded {} seconds", stringify!($case), $seconds)
                })?
        }
    };
}

// Cases, grouped by what the examples exercise.
mod adaptation;
mod benches;
mod data_channels;
mod ice;
mod media_routing;
mod mux;
mod playback_recording;
mod recovery;
mod runtime;
