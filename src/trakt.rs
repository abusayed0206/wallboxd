use crate::wallerror::WallError;
use reqwest::{StatusCode, Url, blocking::Client};
use serde::Deserialize;
use std::collections::HashSet;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::Read;

const PAGE_SIZE: usize = 100;
const MAX_PAGES: u32 = 5;
const MAX_POSTER_BYTES: u64 = 8 * 1024 * 1024;

#[derive(Deserialize)]
struct HistoryEntry {
    movie: Movie,
}

#[derive(Deserialize)]
struct Movie {
    ids: MovieIds,
    images: Option<Images>,
}

#[derive(Deserialize)]
struct MovieIds {
    trakt: u64,
}

#[derive(Deserialize)]
struct Images {
    #[serde(default)]
    poster: Vec<String>,
}

fn poster_url(value: &str) -> Option<Url> {
    let url = Url::parse(value)
        .ok()
        .filter(|url| url.has_host())
        .or_else(|| Url::parse(&format!("https://{value}")).ok())?;
    let host = url.host_str()?;
    (url.scheme() == "https"
        && url.username().is_empty()
        && url.password().is_none()
        && url.port().is_none()
        && host.ends_with(".trakt.tv"))
    .then_some(url)
}

pub fn fetch_posters(
    username: &str,
    limit: usize,
    client: &Client,
) -> Result<Vec<Option<String>>, WallError> {
    let client_id = std::env::var("TRAKT_CLIENT_ID")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| {
            option_env!("TRAKT_CLIENT_ID")
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
        })
        .ok_or_else(|| {
            WallError::Other(
                "Trakt needs a public app client ID. Set TRAKT_CLIENT_ID and restart Wallboxd."
                    .into(),
            )
        })?;
    let username = username.trim();
    if username.is_empty()
        || !username
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return Err(WallError::Other("Enter a valid Trakt profile name.".into()));
    }

    let mut endpoint = Url::parse("https://api.trakt.tv/users/").expect("valid Trakt API URL");
    endpoint
        .path_segments_mut()
        .expect("hierarchical URL")
        .pop_if_empty()
        .extend([username, "history", "movies"]);

    let mut movies = HashSet::new();
    let mut posters = Vec::new();
    for page in 1..=MAX_PAGES {
        let mut page_url = endpoint.clone();
        page_url
            .query_pairs_mut()
            // `images` is still gated behind the legacy token on some
            // history endpoints even though the docs say `full` covers it.
            .append_pair("extended", "full,images")
            .append_pair("limit", &PAGE_SIZE.to_string())
            .append_pair("page", &page.to_string());
        let response = client
            .get(page_url)
            .header("trakt-api-version", "2")
            .header("trakt-api-key", client_id.trim())
            .header("accept", "application/json")
            .header("content-type", "application/json")
            .send()?;
        match response.status() {
            StatusCode::UNAUTHORIZED => {
                return Err(WallError::Other(
                    "Trakt rejected the app client ID. Check the TRAKT_CLIENT_ID value.".into(),
                ));
            }
            StatusCode::FORBIDDEN => {
                return Err(WallError::Other(format!(
                    "Trakt history for '{username}' is private or this app cannot access it. Wallboxd currently supports public history."
                )));
            }
            StatusCode::NOT_FOUND => {
                return Err(WallError::NotFound(format!(
                    "Trakt profile '{username}' not found."
                )));
            }
            StatusCode::TOO_MANY_REQUESTS => {
                return Err(WallError::Other(
                    "Trakt rate limit reached. Try again later.".into(),
                ));
            }
            _ => {}
        }
        let response = response.error_for_status()?;
        let pages = response
            .headers()
            .get("x-pagination-page-count")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<u32>().ok());
        let entries: Vec<HistoryEntry> = serde_json::from_reader(response)
            .map_err(|error| WallError::Other(format!("Could not read Trakt history: {error}")))?;
        let last_page = pages.map_or(entries.len() < PAGE_SIZE, |count| page >= count);
        for entry in entries {
            if let Some(url) = entry
                .movie
                .images
                .into_iter()
                .flat_map(|images| images.poster)
                .find_map(|value| poster_url(&value))
                && movies.insert(entry.movie.ids.trakt)
            {
                posters.push(Some(url.into()));
                if posters.len() >= limit {
                    return Ok(posters);
                }
            }
        }
        if last_page {
            break;
        }
    }
    Ok(posters)
}

pub fn load_poster(
    url: &str,
    client: &Client,
    timeout: std::time::Duration,
) -> Option<image::DynamicImage> {
    let url = poster_url(url)?;
    let mut key = DefaultHasher::new();
    url.as_str().hash(&mut key);
    let dir = crate::config::data_dir().join("trakt-posters");
    let file = dir.join(format!("{:016x}.webp", key.finish()));
    if let Ok(bytes) = std::fs::read(&file)
        && let Ok(poster) = image::load_from_memory(&bytes)
    {
        return Some(poster);
    }

    let mut bytes = Vec::new();
    client
        .get(url)
        .timeout(timeout)
        .send()
        .ok()?
        .error_for_status()
        .ok()?
        .take(MAX_POSTER_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > MAX_POSTER_BYTES {
        return None;
    }
    let poster = image::load_from_memory(&bytes).ok()?;
    // Cache the original for reuse at other screen sizes. An unwritable cache
    // is a failed tile so an uncached download cannot recur on every refresh.
    std::fs::create_dir_all(&dir).ok()?;
    std::fs::write(file, &bytes).ok()?;
    Some(poster)
}

#[cfg(test)]
mod tests {
    use super::poster_url;

    #[test]
    fn accepts_only_https_trakt_posters() {
        assert!(poster_url("walter-r2.trakt.tv/images/poster.webp").is_some());
        assert!(poster_url("https://walter-r2.trakt.tv/images/poster.webp").is_some());
        for url in [
            "http://walter-r2.trakt.tv/a",
            "eviltrakt.tv/a",
            "https://trakt.tv.example.com/a",
            "https://user@walter-r2.trakt.tv/a",
        ] {
            assert!(poster_url(url).is_none(), "{url}");
        }
    }
}
