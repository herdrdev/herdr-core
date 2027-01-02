# iroh 1.7.0

The published relay actor keeps the original ticket across reconnects. Our
patch reads the current relay map on each dial. If the URL or its ticket is
missing, the client dials without a ticket. Renewal leaves live streams and
the existing retry behavior intact.

The base is the crates.io archive (SHA-256
`1a77268a1eee8cc08d4379f5ec1fb141ed801e8d3b002cd2eaa339505dcb0359`).
Only `src/socket/transports/relay/actor.rs` differs. Remove this copy, the
workspace patch and exclusion, and the local notice exceptions in
`scripts/notices` and `tests/m0.rs` when an upstream release passes
`relay_redial_uses_the_renewed_ticket`. Regenerate the lockfile and notices.
