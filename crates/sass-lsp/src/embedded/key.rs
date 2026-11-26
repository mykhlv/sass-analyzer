use tower_lsp_server::ls_types::Uri;

const FRAGMENT_PREFIX: &str = "style-";

/// The URI a style block is known by inside the server: its host's, with the
/// block's ordinal as the fragment. A `#` in a file name is `%23` in its URI, so a
/// literal one always starts the fragment, and an editor sends none on a file.
///
/// A block key never leaves the process.
pub(crate) fn block_key(host: &Uri, ordinal: u32) -> Uri {
    let host = host.as_str();
    let host = &host[..host.find('#').unwrap_or(host.len())];
    format!("{host}#{FRAGMENT_PREFIX}{ordinal}")
        .parse()
        .expect("a URI stays one with its fragment replaced")
}

/// The host and the ordinal of a block key; `None` for any other URI.
pub(crate) fn split(uri: &Uri) -> Option<(Uri, u32)> {
    let (host, ordinal) = parts(uri.as_str())?;
    Some((host.parse().ok()?, ordinal))
}

pub(crate) fn is_block_key(uri: &Uri) -> bool {
    parts(uri.as_str()).is_some()
}

fn parts(uri: &str) -> Option<(&str, u32)> {
    let (host, fragment) = uri.split_once('#')?;
    let digits = fragment.strip_prefix(FRAGMENT_PREFIX)?;
    let canonical =
        digits.bytes().all(|b| b.is_ascii_digit()) && (digits == "0" || !digits.starts_with('0'));
    if !canonical {
        return None;
    }
    Some((host, digits.parse().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn uri(s: &str) -> Uri {
        s.parse().unwrap()
    }

    #[test]
    fn block_key_appends_the_ordinal() {
        assert_eq!(
            block_key(&uri("file:///p/App.vue"), 0).as_str(),
            "file:///p/App.vue#style-0"
        );
        assert_eq!(
            block_key(&uri("file:///p/App.vue"), 12).as_str(),
            "file:///p/App.vue#style-12"
        );
    }

    #[test]
    fn round_trip() {
        let hosts = [
            "file:///p/App.vue",
            "file:///c%3A/Users/me/App.vue",
            "file:///p/My%20File%20%231.svelte",
            "file:///p/%D0%BA%D0%BD%D0%BE%D0%BF%D0%BA%D0%B0.astro",
            "file:///p/App.vue?type=style&index=0",
            "untitled:Untitled-1",
        ];
        for host in hosts {
            let host = uri(host);
            for ordinal in [0, 1, 9, 10, u32::MAX] {
                let key = block_key(&host, ordinal);
                assert!(is_block_key(&key), "{key:?}");
                assert_eq!(split(&key), Some((host.clone(), ordinal)), "{key:?}");
            }
        }
    }

    #[test]
    fn block_key_replaces_a_fragment_of_the_host() {
        let key = block_key(&uri("file:///p/App.vue#L10"), 2);
        assert_eq!(key.as_str(), "file:///p/App.vue#style-2");
        assert_eq!(split(&key), Some((uri("file:///p/App.vue"), 2)));
    }

    #[test]
    fn keys_of_one_host_differ_and_keep_its_path() {
        let host = uri("file:///p/App.vue");
        let (a, b) = (block_key(&host, 0), block_key(&host, 1));
        assert_ne!(a, b);
        assert_ne!(a, host);
        assert_eq!(a.to_file_path(), host.to_file_path());
    }

    #[test]
    fn other_uris_are_no_block_keys() {
        let others = [
            "file:///p/App.vue",
            "file:///p/a.scss",
            "file:///p/App.vue#L10",
            "file:///p/App.vue#style-",
            "file:///p/App.vue#style-x",
            "file:///p/App.vue#style-1x",
            "file:///p/App.vue#style--1",
            "file:///p/App.vue#style-+1",
            "file:///p/App.vue#style-01",
            "file:///p/App.vue#style-4294967296",
            "file:///p/App.vue#STYLE-1",
            "file:///p/style-1.vue",
            "file:///p/a%23style-1.vue",
            "file:///p/App.vue?style-1",
        ];
        for other in others {
            let other = uri(other);
            assert!(!is_block_key(&other), "{other:?}");
            assert_eq!(split(&other), None, "{other:?}");
        }
    }
}
