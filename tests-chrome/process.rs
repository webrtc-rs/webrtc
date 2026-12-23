//! What the Chrome driver of rtc asks about the version of DTLS.
use std::cell::Cell;

thread_local! {
    /// Each case and the driver that it starts run on a thread of their own.
    static EXPECTED: Cell<&'static str> = const { Cell::new("FEFC") };
}

/// What Chrome has to report as `tlsVersion` in this case. It is DTLS 1.3, which both sides
/// allow by default, unless the case has set another one.
pub fn expected_tls_version() -> &'static str {
    EXPECTED.get()
}

/// Makes this case expect DTLS 1.2.
pub fn expect_dtls12() {
    EXPECTED.set("FEFD");
}
