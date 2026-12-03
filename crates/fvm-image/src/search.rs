//! `fvm search`: images on Docker Hub, and in fvm's library.

use serde::Deserialize;

use crate::ImageError;
use crate::library::LIBRARY;

const SEARCH_URL: &str = "https://hub.docker.com/v2/search/repositories/";

/// One search hit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchResult {
    /// What to pull.
    pub name: String,
    /// One line about it.
    pub description: String,
    /// Docker Hub stars; 0 for library entries.
    pub stars: u64,
    /// A Docker official image.
    pub official: bool,
    /// In fvm's tested library.
    pub library: bool,
}

#[derive(Deserialize)]
struct Page {
    #[serde(default)]
    results: Vec<Hit>,
}

#[derive(Deserialize)]
struct Hit {
    repo_name: String,
    #[serde(default)]
    short_description: String,
    #[serde(default)]
    star_count: u64,
    #[serde(default)]
    is_official: bool,
}

/// Library entries matching `query`, then Docker Hub's best `limit` hits.
pub async fn search(query: &str, limit: usize) -> Result<Vec<SearchResult>, ImageError> {
    let mut results: Vec<SearchResult> = library_matches(query);
    let client = reqwest::Client::builder()
        .user_agent(concat!("fvm/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|err| ImageError::Registry(err.to_string()))?;
    let page: Page = client
        .get(SEARCH_URL)
        .query(&[
            ("query", query),
            ("page_size", &limit.clamp(1, 100).to_string()),
        ])
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(|err| ImageError::Registry(format!("Docker Hub search: {err}")))?
        .json()
        .await
        .map_err(|err| ImageError::Registry(format!("Docker Hub search: {err}")))?;
    for hit in page.results {
        if results.iter().any(|known| known.name == hit.repo_name) {
            continue;
        }
        results.push(SearchResult {
            name: hit.repo_name,
            description: hit.short_description,
            stars: hit.star_count,
            official: hit.is_official,
            library: false,
        });
    }
    Ok(results)
}

fn library_matches(query: &str) -> Vec<SearchResult> {
    let query = query.to_ascii_lowercase();
    LIBRARY
        .iter()
        .filter(|image| {
            image.name.contains(&query)
                || image.reference.contains(&query)
                || image.about.to_ascii_lowercase().contains(&query)
        })
        .map(|image| SearchResult {
            name: image.name.to_owned(),
            description: image.about.to_owned(),
            stars: 0,
            official: false,
            library: true,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn library_entries_match_by_name_or_description() {
        let names: Vec<String> = library_matches("kali")
            .into_iter()
            .map(|r| r.name)
            .collect();
        assert_eq!(names, ["kali"]);
        assert!(library_matches("ubuntu").len() >= 2);
        assert!(library_matches("no-such-thing").is_empty());
    }
}
