use std::time::Duration;

use url::Url;

use crate::http::{ClientPool, HttpClient, RequestId, Response};
use crate::isbn::Isbn;
use crate::records::{BookRecord, CatalogueError, CatalogueRequest};

/// How many records a search returns at most.
const RESULT_LIMIT: usize = 5;

/// Looks books up in the national library catalogue.
pub struct CatalogueClient {
    base_url: Url,
    language: String,
    timeout: Duration,
    pool: ClientPool,
}

impl CatalogueClient {
    /// Finds the catalogue's record of the book with `isbn`, `None` when it has none.
    pub async fn find_by_isbn(&self, isbn: Isbn) -> Result<Option<BookRecord>, CatalogueError> {
        let edition = isbn.to_isbn13();
        let request_id = RequestId::new();
        tracing::debug!(%edition, %request_id, "searching the catalogue");

        let http = self.pool.checkout().await?;
        CatalogueRequest::search_by_isbn(self.base_url.join("search")?, &edition, RESULT_LIMIT)
            .header("Accept-Language", &self.language)
            .header("X-Request-Id", request_id.as_str())
            .timeout(self.timeout)
            .send(&http)
            .await
            .and_then(Response::error_for_status)
            .map(|response| {
                response.first_match().map(|found| BookRecord {
                    isbn: edition,
                    title: found.title,
                    authors: found.authors,
                })
            })
            .map_err(CatalogueError::from)
    }

    /// The covers the catalogue holds for `isbn`, largest first.
    pub async fn covers(&self, isbn: Isbn) -> Result<Vec<Url>, CatalogueError> {
        let http = self.pool.checkout().await?;
        let mut covers = CatalogueRequest::covers(self.base_url.join("covers")?, &isbn)
            .timeout(self.timeout)
            .send(&http)
            .await?
            .covers();
        covers.sort_by_key(|cover| std::cmp::Reverse(cover.width));
        Ok(covers.into_iter().map(|cover| cover.url).collect())
    }
}
