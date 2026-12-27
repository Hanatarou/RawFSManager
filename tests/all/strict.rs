//! A missing fixture normally skips its test. With `RAWFS_REQUIRE_FIXTURES=1`
//! (set it in CI and before a release) it fails the test instead, so a test
//! that checks nothing can no longer pass.

/// Whether the variable asks for it: set, not empty and not "0".
pub fn required(var: &str) -> bool {
    std::env::var_os(var).is_some_and(|v| !v.is_empty() && v != "0")
}

pub fn missing(what: &str) {
    if required("RAWFS_REQUIRE_FIXTURES") {
        panic!("required fixture missing: {what} (RAWFS_REQUIRE_FIXTURES is set)");
    }
}

/// A program or a right of the machine (mounting, loop devices) that is not
/// there: the test skips, unless `RAWFS_REQUIRE_TOOLS` asks for everything.
pub fn missing_tool(what: &str) {
    if required("RAWFS_REQUIRE_TOOLS") {
        panic!("required tool missing: {what} (RAWFS_REQUIRE_TOOLS is set)");
    }
}
