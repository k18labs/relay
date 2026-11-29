# Local h3-quinn patch

This directory is the `h3-quinn 0.0.10` crate source, copied from the crates.io
release and patched for Relay. Upstream issue
[hyperium/h3#361](https://github.com/hyperium/h3/issues/361) documents that
`RecvStream::stop_sending` panics while `poll_data` has moved the Quinn stream
into its pending read future. The patch stores a one-shot sender beside that
future so Relay can wake the pending read. Relay then polls the receive stream
once more, driving the future to apply the requested Quinn stop code and return
that code through the receive-stream error. This keeps Quinn and HTTP/3 parsing
in their upstream libraries.

The patch is local and pinned by `Cargo.lock`. Keep its diff narrow, preserve
the upstream license, and retain the Relay integration test that checks the
peer-observed `H3_REQUEST_CANCELLED` code, a 408 response, and a later request
on the same connection. Reevaluate and remove this patch when an upstream
release fixes the behavior and passes that regression.
