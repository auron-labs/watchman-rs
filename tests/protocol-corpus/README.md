# Protocol corpus

These are fixed BSER frames for the codec and framing regression tests.  The
wire forms were hand-transcribed on 2026-09-15 from the public Watchman BSER
format documentation, <https://facebook.github.io/watchman/docs/bser>, rather
than emitted by this repository's serializer.  The labels describe the
documented value grammar used for each frame; `malformed-*` inputs deliberately
violate its signed-length or payload-boundary rules.

`success-envelope.hex`, `error-envelope.hex`, and `unilateral-envelope.hex`
are the documented object envelopes. `byte-string.hex` preserves a non-UTF-8
`BSER_BYTESTRING`. `template-skip-null.hex` is the documented template form
with both `BSER_SKIP` (a missing key) and `BSER_NULL`. `singleton-result.hex`
has a one-element file result whose fields are scalar values. The framing
tests concatenate the valid envelope files and split each one at every byte
boundary; no separate generated frame is checked in for those cases.

This record documents a specification-derived source and manual generation;
it does not claim that these fixtures were captured from an independently run
Watchman daemon.
