use futures::future::join_all;

use crate::api::{Api, ApiError, Card, Document, Hit, Session};

pub struct DossierError {
    pub request: String,
    pub error: ApiError,
}

pub struct Dossier {
    pub document: Option<Document>,
    pub cards: Vec<Card>,
    pub errors: Vec<DossierError>,
}

/// Function 1: document search.
pub async fn find_documents(
    api: &Api,
    session: &Session,
    query: &str,
) -> Result<Vec<Hit>, ApiError> {
    api.search(session, query).await
}

/// Function 2: gather sub-documents from a document.
pub async fn build_dossier(api: &Api, session: &Session, id: &str) -> Dossier {
    let (document, related) = tokio::join!(
        api.document(session, id),
        related_cards(api, session, id)
    );

    let mut errors = Vec::new();

    let document = match document {
        Ok(document) => Some(document),
        Err(error) => {
            errors.push(DossierError {
                request: format!("document '{id}'"),
                error,
            });
            None
        }
    };

    let mut cards = Vec::new();
    match related {
        Ok(results) => {
            for (card_id, result) in results {
                match result {
                    Ok(card) => cards.push(card),
                    Err(error) => errors.push(DossierError {
                        request: format!("card '{card_id}'"),
                        error,
                    }),
                }
            }
        }
        Err(error) => errors.push(DossierError {
            request: format!("links '{id}'"),
            error,
        }),
    }

    Dossier {
        document,
        cards,
        errors,
    }
}

type CardResults = Vec<(String, Result<Card, ApiError>)>;

/// Chain of futures: document's links -> document's cards.
async fn related_cards(
    api: &Api,
    session: &Session,
    id: &str,
) -> Result<CardResults, ApiError> {
    let links = api.links(session, id).await?;

    let cards = join_all(links.into_iter().map(|link| async move {
        let card = api.card(session, &link).await;
        (link, card)
    }))
    .await;

    Ok(cards)
}
