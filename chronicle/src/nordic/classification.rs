//! The one entry point the poll, `nordic-live` and its Slack posts classify an
//! MFN item through (NEX-357): [`super::classify::classify_item`], plus the log
//! line and metric for an item whose `sub:` tags and title disagree.

use super::classify::{classify_item, Classification, TagConflict};
use super::feed::NewsItem;
use tracing::{info, warn};

/// Counter of items whose `sub:` tags and title disagree, by `direction`.
pub const CONFLICTS_METRIC: &str = "nordic_classifier_tag_conflicts_total";

/// Every `direction` label of [`CONFLICTS_METRIC`].
const DIRECTIONS: [TagConflict; 3] = [
    TagConflict::TagSaysReport,
    TagConflict::TitleSaysReport,
    TagConflict::BothTagFamilies,
];

/// Registers [`CONFLICTS_METRIC`] at zero for every direction.
pub fn describe_metrics() {
    for d in DIRECTIONS {
        metrics::counter!(CONFLICTS_METRIC, "direction" => d.as_str()).absolute(0);
    }
}

/// Classifies `item` by its tags and title. When the tags and the title
/// disagree (the tags decide), logs it with the news id and counts it in
/// [`CONFLICTS_METRIC`]: at `info` for a report only the tag sees (an annual
/// report document), at `warn` when the title reads like a report the tags
/// rule out, so a real report MFN tagged `sub:ci:other` is noticed.
pub fn classify(item: &NewsItem) -> Classification {
    let c = classify_item(&item.tags, &item.title);
    if let Some(conflict) = c.conflict {
        let direction = conflict.as_str();
        match conflict {
            TagConflict::TagSaysReport => {
                info!(news_id = %item.news_id, direction, tags = ?item.tags, title = %item.title,
                      "MFN sub: tag and title disagree; the tag decides")
            }
            TagConflict::TitleSaysReport | TagConflict::BothTagFamilies => {
                warn!(news_id = %item.news_id, direction, tags = ?item.tags, title = %item.title,
                      "MFN sub: tag and title disagree; the tag decides")
            }
        }
        metrics::counter!(CONFLICTS_METRIC, "direction" => direction).increment(1);
    }
    c
}
