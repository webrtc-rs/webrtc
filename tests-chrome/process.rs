//! What the Chrome driver of rtc asks about the version of DTLS.
use std::cell::Cell;

thread_local! {
    /// Each case and the driver that it starts run on a thread of their own.
    static EXPECTED: Cell<&'static str> = const { Cell::new("FEFD") };
}

/// What Chrome has to report as `tlsVersion` in this case. It is DTLS 1.2, the default, unless the
/// case has set another one.
pub fn expected_tls_version() -> &'static str {
    EXPECTED.get()
}

/// Makes this case expect DTLS 1.3.
pub fn expect_dtls13() {
    EXPECTED.set("FEFC");
}
