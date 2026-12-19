//! Readarr discovery: which book files carry the sharerr tag.
//!
//! The simplest of the walks. Tags live on the *author*, so tagging one shares
//! their whole catalogue — the same series-level surprise Sonarr and Lidarr have —
//! and Readarr's unit of import is a `bookFile`, one per book, with none of the
//! multi-track ambiguity music has.
//!
//! Readarr is on API `v1`. Note also that upstream Readarr is no longer actively
//! maintained; this walk is deliberately conservative about which fields it needs,
//! so a fork that drifts slightly still works.

use serde::Deserialize;
use sharerr_core::{ExternalIds, MediaSpec};

use crate::client::ArrClient;
use crate::error::Result;
use crate::models::{MediaInfo, non_empty};
use crate::{Discovered, Tagged, Walked, fetch_tagged, join_by_parent};

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Author {
    id: i64,
    #[serde(default)]
    author_name: String,
    #[serde(default)]
    tags: Vec<i64>,
}

impl Tagged for Author {
    fn tags(&self) -> &[i64] {
        &self.tags
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Book {
    id: i64,
    #[serde(default)]
    title: String,
    #[serde(default)]
    foreign_book_id: Option<String>,
    #[serde(default)]
    editions: Vec<Edition>,
}

/// One published edition. The ISBN lives here rather than on the book, because a
/// work can have many.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Edition {
    #[serde(default)]
    isbn13: Option<String>,
    #[serde(default)]
    monitored: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct BookFile {
    id: i64,
    #[serde(default)]
    book_id: i64,
    #[serde(default)]
    path: String,
    #[serde(default)]
    size: u64,
    #[serde(default)]
    scene_name: Option<String>,
    /// Audiobooks only. An ebook has no streams to analyse, so Readarr reports
    /// `null` here for most of a typical library — which the shared
    /// [`MediaInfo::into_meta`] already collapses to "unknown" rather than
    /// "nothing", the same as an *arr that has not got round to a file yet.
    #[serde(default)]
    media_info: Option<MediaInfo>,
}

/// What one tagged author needs fetching for it.
type AuthorPayload = (Vec<Book>, Vec<BookFile>);

async fn fetch_author(client: &ArrClient, author: &Author) -> Result<AuthorPayload> {
    // Independent lookups, so they run concurrently — per tagged author this
    // halves the round trips paid in sequence.
    let by_author = [("authorId", author.id)];
    tokio::try_join!(
        client.get::<Vec<Book>, _>("book", &by_author),
        client.get::<Vec<BookFile>, _>("bookfile", &by_author),
    )
}

/// Readarr's development settings; only the metadata server is read.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DevelopmentConfig {
    #[serde(default)]
    metadata_source: Option<String>,
}

/// Whether `foreignBookId` is a Hardcover id rather than a Goodreads one.
/// Bookshelf's `hardcover` images point the metadata server at
/// `hardcover.bookinfo.pro`; nothing else in the API names the provider, so a
/// self-hosted server is recognised only if its host says `hardcover` too.
async fn uses_hardcover(client: &ArrClient) -> bool {
    match client
        .get::<DevelopmentConfig, _>("config/development", &())
        .await
    {
        Ok(config) => config
            .metadata_source
            .as_deref()
            .is_some_and(names_hardcover),
        Err(err) => {
            tracing::debug!(error = %err, "metadata source unreadable; book ids taken as Goodreads");
            false
        }
    }
}

fn names_hardcover(metadata_source: &str) -> bool {
    url::Url::parse(metadata_source.trim())
        .ok()
        .and_then(|url| url.host_str().map(str::to_ascii_lowercase))
        .is_some_and(|host| host.contains("hardcover"))
}

pub(crate) async fn discover(client: &ArrClient, tag_ids: &[i64]) -> Result<Walked> {
    let authors: Vec<Author> = client.get("author", &()).await?;
    // Concurrent across authors as well as within one — see `fetch_tagged` —
    // and with the metadata-source probe, which only the ids read.
    let (fetched, hardcover) = tokio::join!(
        fetch_tagged(client, &authors, tag_ids, "readarr authors", fetch_author),
        uses_hardcover(client),
    );
    let fetched = fetched?;

    let mut discovered = Vec::new();
    for (author, (books, files)) in fetched {
        if files.is_empty() {
            tracing::debug!(author = %author.author_name, "tagged but has no files on disk");
            continue;
        }

        let joined = join_by_parent(
            &books,
            files,
            |b| b.id,
            |f| f.book_id,
            |f| f.id,
            &author.author_name,
            "book",
        );

        let mut items = Vec::with_capacity(joined.len());
        for (book, file) in joined {
            let isbn = pick_isbn(&book.editions);
            let work_id = non_empty(book.foreign_book_id.clone());
            let (goodreads, hardcover) = if hardcover {
                (None, work_id)
            } else {
                (work_id, None)
            };

            let item = Discovered {
                source: client.kind(),
                source_id: author.id,
                file_id: file.id,
                spec: MediaSpec::Book {
                    author: author.author_name.clone(),
                    title: book.title.clone(),
                },
                arr_path: file.path.into(),
                size: file.size,
                ids: ExternalIds {
                    goodreads,
                    hardcover,
                    isbn,
                    ..ExternalIds::default()
                },
                scene_name: non_empty(file.scene_name),
                // Lidarr and Readarr report no pre-rename path.
                original_path: None,
                // Populated for an audiobook, `None` for an ebook.
                media: file.media_info.and_then(MediaInfo::into_meta),
                scene: None,
            };
            items.push(item);
        }
        discovered.push((author.tags.clone(), items));
    }

    Ok(discovered)
}

/// The monitored edition first — that is the one the operator actually has —
/// falling back to any edition that carries an ISBN at all.
fn pick_isbn(editions: &[Edition]) -> Option<String> {
    editions
        .iter()
        .find(|e| e.monitored && e.isbn13.is_some())
        .or_else(|| editions.iter().find(|e| e.isbn13.is_some()))
        .and_then(|e| non_empty(e.isbn13.clone()))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    fn edition(isbn: Option<&str>, monitored: bool) -> Edition {
        Edition {
            isbn13: isbn.map(str::to_owned),
            monitored,
        }
    }

    /// The monitored edition is the one the operator actually holds, so its ISBN is
    /// the one a friend should match on.
    #[test]
    fn the_monitored_edition_supplies_the_isbn() {
        let editions = vec![
            edition(Some("9780000000001"), false),
            edition(Some("9780000000002"), true),
        ];
        assert_eq!(pick_isbn(&editions).as_deref(), Some("9780000000002"));
    }

    /// A book with no monitored edition still has a usable id — better an ISBN from
    /// another edition than none at all.
    #[test]
    fn an_unmonitored_edition_is_better_than_no_isbn() {
        let editions = vec![edition(None, true), edition(Some("9780000000003"), false)];
        assert_eq!(pick_isbn(&editions).as_deref(), Some("9780000000003"));
    }

    #[test]
    fn a_hardcover_metadata_host_is_recognised() {
        assert!(names_hardcover("https://hardcover.bookinfo.pro"));
        assert!(names_hardcover(" https://Hardcover.example.net/api "));
        assert!(!names_hardcover("https://api.bookinfo.pro"));
        assert!(!names_hardcover("https://api.bookinfo.club/hardcover"));
        assert!(!names_hardcover(""));
        assert!(!names_hardcover("not a url"));
    }

    #[test]
    fn a_book_with_no_isbn_anywhere_reports_none() {
        assert_eq!(pick_isbn(&[edition(None, true)]), None);
    }
}
