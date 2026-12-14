//! How each provider's data is read, from `providers.json`, the file the
//! frontend imports too. A tool marked `offByDefault` stays off until the
//! user turns it on, and Settings shows that tool's note from the same file;
//! one file keeps the backend and the UI from drifting apart. Every tool with
//! an unofficial read path must be off by default (tested below).

use std::sync::LazyLock;

use serde::Deserialize;

/// How a read path reaches the vendor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum Access {
    /// The tool's own program answers, with its own login.
    OwnProgram,
    /// An API the vendor documents for this use.
    DocumentedApi,
    /// A private endpoint, reached with the tool's stored login.
    Unofficial,
}

/// The fields the backend needs; the rest (what each path reads, the note
/// copy) is for the frontend.
#[derive(Debug, Deserialize)]
#[cfg_attr(not(test), allow(dead_code))]
struct ReadPath {
    access: Access,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProviderAccess {
    id: String,
    /// Read only by the tests, which hold every unofficial read to
    /// `off_by_default`.
    #[cfg_attr(not(test), allow(dead_code))]
    reads: Vec<ReadPath>,
    #[serde(default)]
    off_by_default: bool,
}

#[derive(Debug, Deserialize)]
struct Catalog {
    providers: Vec<ProviderAccess>,
}

static CATALOG: LazyLock<Vec<ProviderAccess>> = LazyLock::new(|| {
    serde_json::from_str::<Catalog>(include_str!("../providers.json"))
        .expect("providers.json is valid")
        .providers
});

fn provider(id: &str) -> Option<&'static ProviderAccess> {
    CATALOG.iter().find(|entry| entry.id == id)
}

/// Off until turned on in Settings. Ids the file does not know (a retired
/// meter in an old prefs file) are not.
pub fn opt_in(id: &str) -> bool {
    provider(id).is_some_and(|entry| entry.off_by_default)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prefs::{
        PROVIDER_ANTIGRAVITY, PROVIDER_CLAUDE, PROVIDER_CODEX, PROVIDER_CURSOR, PROVIDER_DEVIN,
        PROVIDER_OPENCODE,
    };
    use crate::registry::Provider;

    #[test]
    fn every_provider_is_described_once() {
        for provider in Provider::ALL {
            let entries = CATALOG
                .iter()
                .filter(|entry| entry.id == provider.key())
                .count();
            assert_eq!(entries, 1, "{provider:?}");
        }
        assert_eq!(CATALOG.len(), Provider::ALL.len());
        assert!(CATALOG.iter().all(|entry| !entry.reads.is_empty()));
    }

    #[test]
    fn every_tool_with_an_unofficial_read_is_off_by_default() {
        for entry in CATALOG.iter() {
            let unofficial = entry
                .reads
                .iter()
                .any(|read| read.access == Access::Unofficial);
            assert!(!unofficial || entry.off_by_default, "{}", entry.id);
        }
    }

    #[test]
    fn cursor_and_devin_are_opt_in() {
        assert!(opt_in(PROVIDER_CURSOR));
        assert!(opt_in(PROVIDER_DEVIN));
        for id in [
            PROVIDER_CODEX,
            PROVIDER_CLAUDE,
            PROVIDER_OPENCODE,
            PROVIDER_ANTIGRAVITY,
        ] {
            assert!(!opt_in(id), "{id}");
        }
        assert!(!opt_in("gemini"));
        let tier = |id: &str| provider(id).map(|entry| entry.reads[0].access);
        assert_eq!(tier(PROVIDER_OPENCODE), Some(Access::DocumentedApi));
        assert_eq!(tier(PROVIDER_CLAUDE), Some(Access::OwnProgram));
        // Devin reads through its own CLI, and stays off only by choice.
        assert_eq!(tier(PROVIDER_DEVIN), Some(Access::OwnProgram));
        assert_eq!(tier(PROVIDER_CURSOR), Some(Access::Unofficial));
    }
}
