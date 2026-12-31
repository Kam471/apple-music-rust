//! A rolling week of play counts, using the same local dates as Most Played.
use crate::{Db, DbError};
use am_core::Track;
use chrono::{Days, NaiveDate};
use sqlx::Row;

#[derive(Debug, Clone)]
pub struct Day {
    pub date: NaiveDate,
    pub plays: i64,
    pub songs: usize,
    /// Missing cached metadata never removes a play from the totals.
    pub top: Option<Box<(Track, i64)>>,
}

#[derive(Debug, Clone)]
pub struct Week {
    /// Oldest first, with today on the right.
    pub days: [Day; 7],
    pub previous: i64,
}

impl Week {
    pub fn plays(&self) -> i64 {
        self.days.iter().map(|day| day.plays).sum()
    }
}

/// Include today and compare against the seven days before this window.
/// Restrict the UTC range before grouping. Local dates can span 23 or 25 hours.
pub async fn week(db: &Db, kind: &str, today: NaiveDate) -> Result<Week, DbError> {
    let first = today - Days::new(6);
    let mut week = Week {
        days: std::array::from_fn(|i| Day {
            date: first + Days::new(i as u64),
            plays: 0,
            songs: 0,
            top: None,
        }),
        previous: 0,
    };
    let rows = sqlx::query(
        "WITH daily AS (
            SELECT date(played_at, 'localtime') AS day, entity_id, COUNT(*) AS n,
                   MAX(played_at) AS last_play
            FROM plays INDEXED BY idx_plays_at
            WHERE entity_kind = ?1
              AND played_at >= datetime(?2, 'utc')
              AND played_at < datetime(?3, 'utc')
            GROUP BY day, entity_id
         ), ranked AS (
            SELECT day, entity_id, n,
                   SUM(n) OVER (PARTITION BY day) AS plays,
                   COUNT(*) OVER (PARTITION BY day) AS songs,
                   ROW_NUMBER() OVER (
                       PARTITION BY day ORDER BY n DESC, last_play DESC, entity_id
                   ) AS place
            FROM daily
         )
         SELECT day, entity_id, n, plays, songs FROM ranked WHERE place = 1",
    )
    .bind(kind)
    .bind(first - Days::new(7))
    .bind(today + Days::new(1))
    .fetch_all(db.pool())
    .await?;

    let mut leaders = Vec::with_capacity(7);
    for row in rows {
        let date: NaiveDate = row.try_get("day")?;
        let plays: i64 = row.try_get("plays")?;
        if date < first {
            week.previous += plays;
        } else if let Some(slot) = week.days.iter_mut().find(|d| d.date == date) {
            slot.plays = plays;
            slot.songs = row.try_get::<i64, _>("songs")? as usize;
            leaders.push((
                date,
                row.try_get::<String, _>("entity_id")?,
                row.try_get::<i64, _>("n")?,
            ));
        }
    }

    let mut ids = Vec::with_capacity(leaders.len());
    for (_, id, _) in &leaders {
        if !ids.contains(id) {
            ids.push(id.clone());
        }
    }
    let tracks = db.cached_tracks(ids).await?;
    // A missing row in the cache shortens the result. Match by ID, never position.
    for (date, id, count) in leaders {
        if let Some(track) = tracks.iter().find(|t| t.id.as_str() == id) {
            week.days[(date - first).num_days() as usize].top =
                Some(Box::new((track.clone(), count)));
        }
    }
    Ok(week)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn day() -> NaiveDate {
        NaiveDate::from_ymd_opt(2025, 1, 3).unwrap()
    }

    async fn cache(db: &Db, id: &str) {
        let track = serde_json::json!({
            "id":id, "title":"Test", "artist":"Test Artist", "album":"Album",
            "qualities":[], "has_lyrics":false, "is_favourite":false
        });
        db.set_kv(&crate::track_metadata_key(id), &track.to_string())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn limits_both_weeks_by_local_midnight_and_kind() {
        let db = Db::open_memory().await.unwrap();
        sqlx::query(
            "INSERT INTO plays (entity_kind, entity_id, played_at) VALUES
             ('track','old',datetime('2024-12-20 23:59:59','utc')),
             ('track','previous',datetime('2024-12-21 00:00:00','utc')),
             ('track','previous',datetime('2024-12-27 23:59:59','utc')),
             ('track','first',datetime('2024-12-28 00:00:00','utc')),
             ('album','album',datetime('2025-01-03 10:00:00','utc')),
             ('track','last',datetime('2025-01-03 23:59:59','utc')),
             ('track','future',datetime('2025-01-04 00:00:00','utc'))",
        )
        .execute(db.pool())
        .await
        .unwrap();
        cache(&db, "last").await;
        let report = week(&db, "track", day()).await.unwrap();
        assert_eq!(report.previous, 2);
        assert_eq!(report.plays(), 2);
        assert_eq!(
            report.days.each_ref().map(|d| d.plays),
            [1, 0, 0, 0, 0, 0, 1]
        );
        assert!(report.days[0].top.is_none());
        assert_eq!(report.days[6].top.as_ref().unwrap().0.id.as_str(), "last");
        db.clear_history().await.unwrap();
        let empty = week(&db, "track", day()).await.unwrap();
        assert_eq!((empty.plays(), empty.previous), (0, 0));
        assert!(empty.days.iter().all(|d| d.top.is_none()));
    }

    #[tokio::test]
    async fn counts_repeats_and_breaks_ties_by_last_play_then_id() {
        let db = Db::open_memory().await.unwrap();
        for id in ["a", "b", "c"] {
            cache(&db, id).await;
        }
        sqlx::query(
            "INSERT INTO plays (entity_kind, entity_id, played_at) VALUES
             ('track','a',datetime('2025-01-01 08:00','utc')),
             ('track','a',datetime('2025-01-01 09:00','utc')),
             ('track','b',datetime('2025-01-01 10:00','utc')),
             ('track','a',datetime('2025-01-02 08:00','utc')),
             ('track','b',datetime('2025-01-02 09:00','utc')),
             ('track','c',datetime('2025-01-03 11:00','utc')),
             ('track','a',datetime('2025-01-03 11:00','utc'))",
        )
        .execute(db.pool())
        .await
        .unwrap();
        let report = week(&db, "track", day()).await.unwrap();
        assert_eq!((report.plays(), report.days[4].songs), (7, 2));
        let winners: Vec<_> = report
            .days
            .iter()
            .filter_map(|d| d.top.as_deref())
            .map(|(song, n)| (song.id.as_str(), *n))
            .collect();
        assert_eq!(winners, [("a", 2), ("b", 1), ("a", 1)]);
    }
}
