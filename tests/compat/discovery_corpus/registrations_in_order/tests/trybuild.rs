// Discovery-corpus fixture (§3.2.1): one `TestCases` value applies its
// registrations in order, as trybuild applies them.
//
// - `tests/ui/*/check.rs` matches two files named `check.rs`: each is a
//   fixture of its own, named by its directory.
// - `tests/ui/a/check.rs`, registered after the glob that matched it,
//   changes that fixture's kind to `pass` (trybuild replaces the kind of a
//   glob match) instead of running it a second time.
// - The `t` bound in the inner scope shadows the runner only there.
// - `tests/ui/b/*.rs` overlaps the first glob on `tests/ui/b/check.rs`:
//   two glob matches name the file once.
// - `tests/ui/a/helper.rs` is the relative `mod` input of
//   `tests/ui/a/check.rs`; no registration matches it, so it is no
//   fixture.

#[test]
fn ui() {
    let t = trybuild::TestCases::new();
    t.compile_fail("tests/ui/*/check.rs");
    t.pass("tests/ui/a/check.rs");
    {
        let t = "not a runner";
        let _ = t;
    }
    t.compile_fail("tests/ui/b/*.rs");
}
