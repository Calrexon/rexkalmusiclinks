# MLS test vectors (cipher suite 2)

Source: https://github.com/mlswg/mls-implementations `test-vectors/` (fetched 06.11.2026).
From each file only the `cipher_suite == 2` (MLS_128_DHKEMP256_AES128GCM_SHA256_P256, DAVE's suite)
entries were kept; `tree-math.json` is suite-independent and was kept whole.

`passive-client-handling-commit.json` was not taken: all 13 suite-2 vectors use an external PSK,
and DAVE does not use PSKs (our code rejects PSKs). Commit processing is tested against davey
(`tests/davey_membership_change.rs`). In `passive-client-welcome.json` the 4 PSK-free vectors are used.
