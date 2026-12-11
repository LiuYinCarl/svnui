//! Work out which SVN author the current user commits as.
//!
//! `svn` has no "who am I" query, so the author is inferred locally from
//! the credentials cached by the client (`svn auth`) and the working-copy
//! URL. Everything here is a pure function over already-fetched strings,
//! so it is unit-tested without a repository — the app layer only fetches
//! the `svn info` / `svn auth` text.

use crate::svn::models::Credential;

/// Resolve the SVN author this client is expected to commit as.
///
/// Resolution order:
/// 1. credentials cached for the repository's host — network realms carry
///    their URL prefix (`<https://host:443> realm`)
/// 2. the account shared by all cached credentials whose realm has no URL
///    (`file://` repositories store the realm as a bare UUID, so step 1
///    cannot match them)
/// 3. the OS account name, which `file://` repositories record as the
///    commit author
///
/// Credentials cached for a *different* server are never used to label
/// commits here: an account name reused at another server says nothing
/// about this repository and could mark a colleague's commits as "mine".
///
/// `None` when nothing can be inferred: the picker then lists the recent
/// messages without the own/other distinction (the previous behaviour),
/// which is also what a wrong guess degrades to — an author that never
/// committed yields no own rows and the picker fills up with the newest
/// messages.
pub fn resolve_author(
    creds: &[Credential],
    repo_root: &str,
    os_user: Option<&str>,
) -> Option<String> {
    if let Some(host) = url_host(repo_root)
        && let Some(name) = agreed_account(
            creds
                .iter()
                .filter(|c| realm_host(&c.realm).as_deref() == Some(host.as_str())),
        )
    {
        return Some(name);
    }
    if let Some(name) = agreed_account(creds.iter().filter(|c| realm_host(&c.realm).is_none())) {
        return Some(name);
    }
    os_user
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_string)
}

/// The single non-empty username all `creds` agree on, if any.
fn agreed_account<'a>(creds: impl Iterator<Item = &'a Credential>) -> Option<String> {
    let mut names = creds
        .map(|c| c.username.trim())
        .filter(|name| !name.is_empty());
    let first = names.next()?;
    names.all(|name| name == first).then(|| first.to_string())
}

/// The OS account name: `%USERNAME%` on Windows, `$USER` elsewhere.
///
/// The order matters on Windows, where MSYS/Cygwin shells (and some
/// launchers) also export `USER`: svn records the native account name for
/// `file://` commits.
pub fn os_user() -> Option<String> {
    let keys: [&str; 2] = if cfg!(windows) {
        ["USERNAME", "USER"]
    } else {
        ["USER", "USERNAME"]
    };
    keys.into_iter().find_map(|key| std::env::var(key).ok())
}

/// Host part of a URL, lowercased. `None` when the URL carries no host —
/// `file:///path` is the common case, and non-URLs never reach here.
fn url_host(url: &str) -> Option<String> {
    let authority = url.split_once("://")?.1.split('/').next()?;
    // drop userinfo (`user@host`) and the port; IPv6 literals are
    // bracketed, so their colons must not be treated as a port separator
    let host = authority.rsplit('@').next()?;
    let host = match host.strip_prefix('[') {
        Some(rest) => rest.split(']').next()?,
        None => host.split(':').next()?,
    };
    if host.is_empty() {
        None
    } else {
        Some(host.to_ascii_lowercase())
    }
}

/// Host part of an `svn auth` realm string, e.g.
/// `<svn://host:3690> myrealm` → `host`.
fn realm_host(realm: &str) -> Option<String> {
    let inner = realm.split_once('<')?.1.split_once('>')?.0;
    url_host(inner)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cred(realm: &str, username: &str) -> Credential {
        Credential {
            realm: realm.to_string(),
            username: username.to_string(),
        }
    }

    #[test]
    fn credentials_for_the_repository_host_win() {
        let creds = vec![
            cred("<https://svn.example.com:443> repo", "alice"),
            cred("<svn://other.example.com:3690> other", "bob"),
        ];
        assert_eq!(
            resolve_author(&creds, "https://svn.example.com/repo/trunk", Some("carol")),
            Some("alice".into())
        );
    }

    #[test]
    fn host_match_ignores_case_and_port() {
        let creds = vec![cred("<https://SVN.Example.COM:8443> repo", "alice")];
        assert_eq!(
            resolve_author(&creds, "https://svn.example.com/repo", None),
            Some("alice".into())
        );
    }

    #[test]
    fn conflicting_accounts_on_the_host_fall_back_to_the_os_user() {
        let creds = vec![
            cred("<https://svn.example.com:443> repo", "alice"),
            cred("<https://svn.example.com:443> repp", "bob"),
        ];
        assert_eq!(
            resolve_author(&creds, "https://svn.example.com/repo", Some("carol")),
            Some("carol".into())
        );
    }

    #[test]
    fn a_single_cached_username_wins_without_a_host() {
        // file:// realms are bare UUIDs: no URL, no host match
        let creds = vec![
            cred("1ade6360-ec55-45ac-9177-18cb56e17359", "alice"),
            cred("01413c8b-ff61-41c0-b036-2b294caa3ce2", "alice"),
        ];
        assert_eq!(
            resolve_author(&creds, "file:///tmp/repo", Some("carol")),
            Some("alice".into())
        );
    }

    #[test]
    fn ambiguous_cache_without_os_user_resolves_to_none() {
        let creds = vec![
            cred("<https://a.example.com> ra", "alice"),
            cred("<https://b.example.com> rb", "bob"),
        ];
        assert_eq!(resolve_author(&creds, "file:///tmp/repo", None), None);
    }

    #[test]
    fn empty_usernames_are_never_picked() {
        let creds = vec![cred("<https://svn.example.com> repo", "  ")];
        assert_eq!(
            resolve_author(&creds, "https://svn.example.com/x", None),
            None
        );
        assert_eq!(resolve_author(&[], "file:///tmp/repo", Some("  ")), None);
        assert_eq!(
            resolve_author(&[], "file:///tmp/repo", Some(" carol ")),
            Some("carol".into())
        );
    }

    #[test]
    fn credentials_for_another_server_are_ignored() {
        // the repository's host has no cached credential: an account
        // cached for a different server must not be assumed to be me
        let creds = vec![cred("<https://svn.other.example:443> repo", "alice")];
        assert_eq!(
            resolve_author(&creds, "https://svn.example.com/repo", Some("carol")),
            Some("carol".into())
        );
        assert_eq!(
            resolve_author(&creds, "https://svn.example.com/repo", None),
            None
        );
    }

    #[test]
    fn file_credentials_resolve_next_to_other_servers() {
        let creds = vec![
            cred("1ade6360-ec55-45ac-9177-18cb56e17359", "alice"),
            cred("<https://svn.other.example:443> repo", "bob"),
        ];
        // URL-less (file://) realms are usable, the foreign host is not
        assert_eq!(
            resolve_author(&creds, "file:///tmp/repo", Some("carol")),
            Some("alice".into())
        );
    }

    #[test]
    fn url_host_shapes() {
        assert_eq!(url_host("file:///tmp/repo"), None);
        assert_eq!(url_host("/tmp/repo"), None);
        assert_eq!(url_host("svn+ssh://me@host:2222/x"), Some("host".into()));
        assert_eq!(url_host("https://[::1]:443/x"), Some("::1".into()));
        assert_eq!(url_host("svn://host"), Some("host".into()));
    }
}
