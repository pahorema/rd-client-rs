//! Outgoing qBittorrent settings, independent from the emulated Web API.

use super::field::section;
use std::{fmt, path::Path};

#[derive(Clone, PartialEq, Eq)]
pub struct SeedingSettings {
    pub enabled: bool,
    pub url: String,
    pub api_key: String,
    pub username: String,
    pub password: String,
    pub root: String,
    pub sources: String,
    pub category: String,
}

impl Default for SeedingSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            url: String::new(),
            api_key: String::new(),
            username: String::new(),
            password: String::new(),
            root: String::new(),
            sources: "radarr,sonarr".into(),
            category: "rd-seeding".into(),
        }
    }
}

impl fmt::Debug for SeedingSettings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SeedingSettings")
            .field("enabled", &self.enabled)
            .field("category", &self.category)
            .field("sources", &self.sources)
            .field("root", &self.root)
            .finish_non_exhaustive()
    }
}

impl SeedingSettings {
    pub fn categories(&self) -> impl Iterator<Item = &str> {
        self.sources
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }

    /// Check locally before testing or saving; never send saved secrets to a new address.
    pub fn validate(&self, previous: &Self, testing: bool) -> Result<(), &'static str> {
        if self.url != previous.url
            && ((!self.api_key.is_empty() && self.api_key == previous.api_key)
                || (!self.password.is_empty() && self.password == previous.password))
        {
            return Err("Clear the saved qBittorrent credentials before changing the Web UI URL.");
        }
        if !self.enabled && !testing && self.url.is_empty() {
            return Ok(());
        }
        if !url::Url::parse(&self.url).is_ok_and(|url| {
            matches!(url.scheme(), "http" | "https")
                && url.has_host()
                && url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none()
                && url.fragment().is_none()
        }) {
            return Err("Enter a qBittorrent HTTP or HTTPS URL without embedded credentials.");
        }
        if !self.enabled && !testing {
            return Ok(());
        }
        let root = Path::new(&self.root);
        if !root.is_absolute()
            || root.parent().is_none()
            || root
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return Err("Use a dedicated absolute path for the seeding directory.");
        }
        if self.categories().next().is_none()
            || self.category.trim().is_empty()
            || self.category != self.category.trim()
            || self
                .categories()
                .any(|s| s.eq_ignore_ascii_case(&self.category))
        {
            return Err("Use a separate qBittorrent category outside the input categories.");
        }
        Ok(())
    }
}

section! {
    SeedingSettings {
        "Enabled" => enabled: bool {
            display_name: "Seed completed downloads in qBittorrent",
            description: "Only verified files start seeding. Turning this off pauses queued handoffs, not torrents already seeding.",
        },
        "Url" => url: String {
            display_name: "qBittorrent Web UI URL",
            description: "Address reachable from RD Client, including the port and any path prefix. Use the real qBittorrent instance, not this server.",
        },
        "ApiKey" => api_key: String {
            display_name: "API key",
            description: "Takes precedence over username and password. Leave empty to use a Web UI login.",
        },
        "Username" => username: String { display_name: "Username", description: "For password authentication only." },
        "Password" => password: String { display_name: "Password", description: "Stored credentials are not sent back to your browser." },
        "SeedPath" => root: String {
            display_name: "Seeding directory",
            description: "A dedicated directory on the download filesystem, mounted at the same absolute path in both clients.",
        },
        "SourceCategories" => sources: String {
            display_name: "Input categories",
            description: "Comma-separated RD Client categories to send to qBittorrent.",
        },
        "Category" => category: String {
            display_name: "qBittorrent category",
            description: "Choose a separate category that Radarr and Sonarr do not monitor.",
        },
    }
}
