//! Keep spawned agents' loopback chat MCP traffic off their HTTP proxy.

const UPPER: &str = "NO_PROXY";
const LOWER: &str = "no_proxy";
const LOOPBACKS: [&str; 3] = ["127.0.0.1", "localhost", "::1"];

/// Apply these values after the configured child environment. Never modify the
/// parent environment or the proxy settings for non-loopback traffic.
pub(crate) fn loopback_exclusions(env: &[(String, String)]) -> [(&'static str, String); 2] {
    loopback_exclusions_with(env, |key| std::env::var(key).ok())
}

fn loopback_exclusions_with(
    env: &[(String, String)],
    inherited: impl Fn(&str) -> Option<String>,
) -> [(&'static str, String); 2] {
    let effective = |key: &str| {
        env.iter()
            .rev()
            .find(|(name, _)| {
                if cfg!(windows) {
                    name.eq_ignore_ascii_case(key)
                } else {
                    name == key
                }
            })
            .map(|(_, value)| value.clone())
            .or_else(|| inherited(key))
    };
    let upper = effective(UPPER);
    let lower = effective(LOWER);
    // A client may recognize only one spelling or give it precedence. If one
    // is missing, carry the other's exclusions over instead of shadowing them.
    // If both exist, preserve each list independently.
    [
        (
            UPPER,
            append_loopbacks(upper.as_deref().or(lower.as_deref())),
        ),
        (
            LOWER,
            append_loopbacks(lower.as_deref().or(upper.as_deref())),
        ),
    ]
}

fn append_loopbacks(existing: Option<&str>) -> String {
    let existing = existing.unwrap_or_default();
    // Keep a standalone wildcard standalone: some clients only treat it as
    // "bypass all" when it is the entire value.
    if existing.trim() == "*" {
        return "*".into();
    }
    let mut entries: Vec<_> = existing
        .split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .collect();
    for host in LOOPBACKS {
        if !entries.iter().any(|entry| entry.eq_ignore_ascii_case(host)) {
            entries.push(host);
        }
    }
    entries.join(",")
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOCAL: &str = "127.0.0.1,localhost,::1";

    fn configured(env: &[(&str, &str)]) -> Vec<(String, String)> {
        env.iter().map(|&(k, v)| (k.into(), v.into())).collect()
    }

    #[test]
    fn sets_both_spellings_with_or_without_a_proxy() {
        for env in [&[][..], &[("HTTP_PROXY", "http://proxy.example:8080")][..]] {
            assert_eq!(
                loopback_exclusions_with(&configured(env), |_| None),
                [(UPPER, LOCAL.into()), (LOWER, LOCAL.into())],
            );
        }
    }

    #[test]
    fn mirrors_existing_inherited_exclusions_when_only_one_spelling_exists() {
        for key in [UPPER, LOWER] {
            let get = |name: &str| (name == key).then(|| ".internal,10.0.0.0/8".to_string());
            let expected = format!(".internal,10.0.0.0/8,{LOCAL}");
            assert_eq!(
                loopback_exclusions_with(&[], get),
                [(UPPER, expected.clone()), (LOWER, expected)],
            );
        }
    }

    #[test]
    fn child_overrides_inherited_exclusions_for_the_same_spelling() {
        let env = configured(&[(UPPER, "old.example"), (UPPER, "child.example")]);
        let get = |name: &str| (name == UPPER).then(|| "parent.example".to_string());
        let expected = format!("child.example,{LOCAL}");
        assert_eq!(
            loopback_exclusions_with(&env, get),
            [(UPPER, expected.clone()), (LOWER, expected)],
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn keeps_both_unix_lists_separate() {
        let env = configured(&[(LOWER, "lower.example,LOCALHOST")]);
        let get = |name: &str| (name == UPPER).then(|| "upper.example".to_string());
        assert_eq!(
            loopback_exclusions_with(&env, get),
            [
                (UPPER, format!("upper.example,{LOCAL}")),
                (LOWER, "lower.example,LOCALHOST,127.0.0.1,::1".into()),
            ],
        );
    }

    #[cfg(windows)]
    #[test]
    fn uses_one_effective_value_for_case_insensitive_windows_environment() {
        let env = configured(&[(UPPER, "old.example"), ("No_Proxy", "new.example")]);
        let expected = format!("new.example,{LOCAL}");
        assert_eq!(
            loopback_exclusions_with(&env, |_| None),
            [(UPPER, expected.clone()), (LOWER, expected)],
        );
    }

    #[test]
    fn leaves_wildcard_and_already_present_loopbacks_intact() {
        assert_eq!(append_loopbacks(Some("*")), "*");
        assert_eq!(append_loopbacks(Some(LOCAL)), LOCAL);
        assert_eq!(append_loopbacks(Some(" , ,")), LOCAL);
    }
}
