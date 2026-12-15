//! Where a finder of a vulnerability is sent, for `--help` and the man page.

/// Where a vulnerability goes, because a Radicle issue replicates to every node that fetched it
/// and cannot be pulled back. The address `SECURITY.md` gives.
pub const SECURITY: &str = "security@radicle.tools";

/// The line `--help` ends with, and `-h` leaves out.
///
/// It ends in no full stop, because a terminal that links an address can take the full stop
/// into the link.
pub fn help_footer() -> String {
    format!("Vulnerabilities: {SECURITY}, never an issue")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The binary carries a copy of a fact `SECURITY.md` owns, so an address moved there alone
    /// would keep sending vulnerabilities to the old one.
    #[test]
    fn the_security_address_is_the_one_security_md_gives() {
        let policy = include_str!("../SECURITY.md");
        assert!(
            policy.contains(SECURITY),
            "SECURITY.md no longer says {SECURITY}"
        );
    }
}
