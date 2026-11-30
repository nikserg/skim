use crate::db::queries::addresses_from_json;
use crate::error::Result;
use crate::state::AppState;
use rusqlite::OptionalExtension;
use serde::Serialize;
use tauri::State;
use unicode_normalization::UnicodeNormalization;

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchHit {
    pub message_id: i64,
    pub thread_id: Option<i64>,
    pub folder_id: i64,
    /// Role of the message's folder (inbox, sent…) — the row's icon.
    pub folder_role: Option<String>,
    /// The other side of the conversation: the sender, or — for mail we sent —
    /// the recipient that matched (else the first). Shows an address instead
    /// of a name when only the address matched, so the match stays on screen.
    pub who: String,
    pub subject: String,
    pub date: i64,
    /// The second line: a stretch of the body around the match when neither
    /// `who` nor the subject shows it, else the message's opening line. None
    /// while the body hasn't been fetched.
    pub preview: Option<String>,
}

/// The words of a search, as typed (quotes dropped — they'd break FTS syntax).
fn raw_terms(input: &str) -> Vec<String> {
    input
        .split_whitespace()
        .map(|t| t.replace('"', ""))
        .filter(|t| !t.is_empty())
        .collect()
}

/// Free text → quoted, prefix-starred FTS5 terms. Empty for no searchable terms.
fn fts_terms(input: &str) -> Vec<String> {
    raw_terms(input)
        .into_iter()
        .map(|t| format!("\"{t}\"*"))
        .collect()
}

/// Turn free text into an FTS5 prefix query: each term quoted + starred,
/// terms ANDed. Returns None for input with no searchable terms.
pub fn build_fts_query(input: &str) -> Option<String> {
    let terms = fts_terms(input);
    if terms.is_empty() {
        None
    } else {
        Some(terms.join(" "))
    }
}

/// Like [`build_fts_query`], but terms are OR-joined — matches ANY word.
/// Returns None when the input has fewer than two terms (OR ≡ AND there).
pub fn build_fts_query_any(input: &str) -> Option<String> {
    let terms = fts_terms(input);
    if terms.len() < 2 {
        None
    } else {
        Some(terms.join(" OR "))
    }
}

#[tauri::command]
pub async fn search_messages(
    state: State<'_, AppState>,
    query: String,
    limit: i64,
    account_id: Option<String>,
) -> Result<Vec<SearchHit>> {
    let Some(fts_query) = build_fts_query(&query) else {
        return Ok(Vec::new());
    };
    let terms = raw_terms(&query);
    let limit = limit.clamp(1, 50);
    state
        .db
        .read("search_messages", move |conn| {
            search_hits(conn, &fts_query, &terms, limit, account_id.as_deref())
        })
        .await
}

/// Search rows with no body show no opening line — and most mail's body is
/// still on the server. The palette names its top few such rows once the
/// query settles; this pulls those bodies (small ones, giving way to any
/// click, as arrival prefetch does) and returns when that's over, so the
/// palette can redraw them. The user is about to open one of these anyway.
#[tauri::command]
pub async fn prefetch_search_bodies(
    state: State<'_, AppState>,
    message_ids: Vec<i64>,
) -> Result<()> {
    const MAX: usize = 3;
    let ids = serde_json::json!(message_ids.into_iter().take(MAX).collect::<Vec<_>>()).to_string();
    let wanted: Vec<(String, i64)> = state
        .db
        .read("prefetch_search_bodies", move |conn| {
            let mut stmt = conn.prepare_cached(
                "SELECT m.account_id, m.id FROM messages m JOIN json_each(?1) j ON j.value = m.id
                 WHERE m.body_state = 0",
            )?;
            let rows = stmt
                .query_map([ids], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
        .await?;
    let mut by_account: std::collections::HashMap<String, Vec<i64>> = Default::default();
    for (account, id) in wanted {
        by_account.entry(account).or_default().push(id);
    }
    let handles: Vec<_> = {
        let engines = state.engines.lock().await;
        by_account
            .into_iter()
            .filter_map(|(account, ids)| engines.get(&account).cloned().map(|h| (h, ids)))
            .collect()
    };
    futures::future::join_all(
        handles
            .into_iter()
            .map(|(h, ids)| async move { h.prefetch_bodies(ids).await }),
    )
    .await;
    Ok(())
}

/// Newest matching conversations first, one row per thread (its newest
/// matching message). A mailbox search is "show me the latest mail about X",
/// so recency beats bm25 relevance — which ranked by term density and jumbled
/// the dates — and a busy thread must not crowd out every other result.
fn search_hits(
    conn: &rusqlite::Connection,
    fts_query: &str,
    terms: &[String],
    limit: i64,
    account_id: Option<&str>,
) -> rusqlite::Result<Vec<SearchHit>> {
    let mut stmt = conn.prepare_cached(
        "WITH hits AS (
           SELECT m.id, m.thread_id, m.folder_id, m.subject, m.from_name, m.from_addr, m.date,
                  m.to_addrs, m.cc_addrs, m.snippet,
                  ROW_NUMBER() OVER (PARTITION BY COALESCE(m.thread_id, -m.id)
                                     ORDER BY m.date DESC, m.id DESC) AS rn
           FROM messages m
           WHERE m.id IN (SELECT rowid FROM messages_fts WHERE messages_fts MATCH ?1)
             AND (?3 IS NULL OR m.account_id = ?3)
         )
         SELECT h.id, h.thread_id, h.folder_id, f.role, h.subject, h.from_name, h.from_addr,
                h.date, h.to_addrs, h.cc_addrs, h.snippet
         FROM hits h LEFT JOIN folders f ON f.id = h.folder_id
         WHERE h.rn = 1
         ORDER BY h.date DESC, h.id DESC
         LIMIT ?2",
    )?;
    let terms: Vec<Vec<char>> = terms
        .iter()
        .map(|t| t.chars().map(fold).collect())
        .collect();
    let rows = stmt
        .query_map(rusqlite::params![fts_query, limit, account_id], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, Option<i64>>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, Option<String>>(4)?,
                r.get::<_, Option<String>>(5)?,
                r.get::<_, Option<String>>(6)?,
                r.get::<_, i64>(7)?,
                r.get::<_, Option<String>>(8)?,
                r.get::<_, Option<String>>(9)?,
                r.get::<_, Option<String>>(10)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut body_stmt =
        conn.prepare_cached("SELECT body_text FROM message_bodies WHERE message_id = ?1")?;
    let mut hits = Vec::with_capacity(rows.len());
    for (id, thread_id, folder_id, role, subject, from_name, from_addr, date, to, cc, snippet) in
        rows
    {
        let subject = subject.unwrap_or_default();
        let outgoing = matches!(role.as_deref(), Some("sent" | "drafts"));
        let mut recipients = addresses_from_json(to.as_deref());
        recipients.extend(addresses_from_json(cc.as_deref()));
        // Mail we sent is about whom it went to; one name is enough to know
        // the row — the recipient that matched, else the first.
        let who = match recipients
            .iter()
            .map(|a| party(a.name.as_deref(), &a.addr, &terms))
            .reduce(|first, p| {
                if find_term(&first, &terms).is_none() && find_term(&p, &terms).is_some() {
                    p
                } else {
                    first
                }
            }) {
            Some(p) if outgoing => p,
            _ => party(
                from_name.as_deref(),
                from_addr.as_deref().unwrap_or(""),
                &terms,
            ),
        };
        let visible = find_term(&who, &terms).is_some() || find_term(&subject, &terms).is_some();
        let around_match = if visible {
            None
        } else {
            body_stmt
                .query_row([id], |r| r.get::<_, Option<String>>(0))
                .optional()?
                .flatten()
                .and_then(|b| excerpt(&b, &terms))
        };
        let opening = snippet
            .map(|s| s.split_whitespace().collect::<Vec<_>>().join(" "))
            .filter(|s| !s.is_empty());
        hits.push(SearchHit {
            message_id: id,
            thread_id,
            folder_id,
            folder_role: role,
            who,
            subject,
            date,
            preview: around_match.or(opening),
        });
    }
    Ok(hits)
}

/// How to name one party of a message: the display name, unless the query
/// matched only the address — then the address, so the match stays visible.
fn party(name: Option<&str>, addr: &str, terms: &[Vec<char>]) -> String {
    match name.map(str::trim).filter(|n| !n.is_empty()) {
        Some(n) if find_term(n, terms).is_some() || find_term(addr, terms).is_none() => n.into(),
        Some(n) if addr.is_empty() => n.into(),
        _ => addr.into(),
    }
}

/// Fold a char the way the FTS tokenizer (`unicode61 remove_diacritics 2`)
/// compares it: base letter, lowercase — so "racun" finds "Račun". One char in,
/// one char out, so folded positions line up with the original text.
fn fold(c: char) -> char {
    let base = c.nfd().next().unwrap_or(c);
    base.to_lowercase().next().unwrap_or(base)
}

/// Char index of the first word in `text` that starts with one of the
/// (already folded) `terms` — the same prefix-of-a-token rule FTS matched by.
fn find_term(text: &str, terms: &[Vec<char>]) -> Option<usize> {
    let folded: Vec<char> = text.chars().map(fold).collect();
    (0..folded.len()).find(|&i| {
        (i == 0 || !folded[i - 1].is_alphanumeric())
            && terms
                .iter()
                .any(|t| !t.is_empty() && folded[i..].starts_with(t))
    })
}

/// A one-line stretch of `body` around the first match: a little lead-in for
/// context, then the rest of the line's worth. None when no word matches
/// (the FTS hit was in a recipient address, say).
fn excerpt(body: &str, terms: &[Vec<char>]) -> Option<String> {
    const BEFORE: usize = 30;
    const TOTAL: usize = 140;
    let flat = body.split_whitespace().collect::<Vec<_>>().join(" ");
    let at = find_term(&flat, terms)?;
    let chars: Vec<char> = flat.chars().collect();
    let mut start = at.saturating_sub(BEFORE);
    // Don't open mid-word: skip ahead to the next word start (never past the match).
    if start > 0 {
        while start < at && chars[start - 1] != ' ' {
            start += 1;
        }
    }
    let end = (start + TOTAL).min(chars.len());
    let mut out = String::new();
    if start > 0 {
        out.push('…');
    }
    out.extend(&chars[start..end]);
    if end < chars.len() {
        out.push('…');
    }
    Some(out)
}

/// Message ids of a thread — used by keyboard shortcuts that act on the
/// selected list row without loading the full thread detail.
#[tauri::command]
pub async fn thread_message_ids(state: State<'_, AppState>, thread_id: i64) -> Result<Vec<i64>> {
    state
        .db
        .read("thread_message_ids", move |conn| {
            let mut stmt = conn.prepare_cached("SELECT id FROM messages WHERE thread_id = ?1")?;
            let rows = stmt
                .query_map(rusqlite::params![thread_id], |r| r.get(0))?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            Ok(rows)
        })
        .await
}

/// Message ids of many threads at once — the bulk-selection path. Calling the
/// per-thread command in a loop would cost one IPC round trip per ticked row,
/// and a bulk selection is routinely dozens of them.
#[tauri::command]
pub async fn thread_message_ids_bulk(
    state: State<'_, AppState>,
    thread_ids: Vec<i64>,
) -> Result<Vec<i64>> {
    state
        .db
        .read("thread_message_ids_bulk", move |conn| {
            message_ids_for_threads(conn, &thread_ids)
        })
        .await
}

/// Split out from the command so it can be tested against a seeded database.
fn message_ids_for_threads(
    conn: &rusqlite::Connection,
    thread_ids: &[i64],
) -> rusqlite::Result<Vec<i64>> {
    if thread_ids.is_empty() {
        return Ok(Vec::new());
    }
    // The ids ride in as a JSON array so the SQL text — and with it the prepared
    // statement cache entry — stays the same whatever the count.
    let ids = serde_json::json!(thread_ids).to_string();
    let mut stmt = conn.prepare_cached(
        "SELECT m.id FROM messages m JOIN json_each(?1) j ON j.value = m.thread_id",
    )?;
    let rows = stmt
        .query_map(rusqlite::params![ids], |r| r.get(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

#[cfg(test)]
mod thread_id_tests {
    use super::message_ids_for_threads;
    use crate::db::models::NewMessage;
    use crate::db::queries::insert_message;
    use crate::db::Db;

    #[test]
    fn collects_every_message_of_the_named_threads() {
        let db = Db::open_in_memory().unwrap();
        db.with(|conn| {
            conn.execute(
                "INSERT INTO accounts (id, email, provider, imap_host, smtp_host, created_at)
                 VALUES ('a1', 'work@example.com', 'custom', 'i.example.com', 's.example.com', 0)",
                [],
            )?;
            conn.execute(
                "INSERT INTO folders (account_id, imap_name, role, display_name, unread_count, sort_order)
                 VALUES ('a1', 'INBOX', 'inbox', 'Inbox', 0, 0)",
                [],
            )?;
            let folder: i64 = conn.query_row("SELECT id FROM folders", [], |r| r.get(0))?;

            let mut ids = Vec::new();
            let mut threads = Vec::new();
            for uid in 1..=4u32 {
                let (id, thread) = insert_message(
                    conn,
                    &NewMessage {
                        account_id: "a1".into(),
                        folder_id: folder,
                        uid,
                        message_id: Some(format!("<{uid}@example.com>")),
                        date: uid as i64,
                        ..Default::default()
                    },
                )?
                .expect("message inserted");
                ids.push(id);
                threads.push(thread);
            }
            // Fold the second message into the first one's conversation, so the
            // set under test is: a two-message thread, a one-message thread, and
            // a third thread we never ask for.
            conn.execute(
                "UPDATE messages SET thread_id = ?1 WHERE id = ?2",
                rusqlite::params![threads[0], ids[1]],
            )?;

            let mut got = message_ids_for_threads(conn, &[threads[0], threads[2]])?;
            got.sort_unstable();
            // Both messages of the first thread, plus the single-message one —
            // and nothing from the thread that was never named.
            let mut want = vec![ids[0], ids[1], ids[2]];
            want.sort_unstable();
            assert_eq!(got, want);

            // No threads means no query and no ids — not "everything".
            assert!(message_ids_for_threads(conn, &[])?.is_empty());
            // An id that matches no thread contributes nothing.
            assert!(message_ids_for_threads(conn, &[999_999])?.is_empty());
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn search_lists_newest_threads_first_once_each() {
        use crate::db::models::Address;
        let db = Db::open_in_memory().unwrap();
        db.with(|conn| {
            conn.execute(
                "INSERT INTO accounts (id, email, provider, imap_host, smtp_host, created_at)
                 VALUES ('a1', 'me@example.com', 'custom', 'i.example.com', 's.example.com', 0)",
                [],
            )?;
            conn.execute(
                "INSERT INTO folders (account_id, imap_name, role, display_name, unread_count, sort_order)
                 VALUES ('a1', 'INBOX', 'inbox', 'Inbox', 0, 0), ('a1', 'Sent', 'sent', 'Sent', 0, 1)",
                [],
            )?;
            let inbox: i64 =
                conn.query_row("SELECT id FROM folders WHERE role = 'inbox'", [], |r| r.get(0))?;
            let sent: i64 =
                conn.query_row("SELECT id FROM folders WHERE role = 'sent'", [], |r| r.get(0))?;
            let msg = |folder: i64, uid: u32, date: i64, subject: &str| NewMessage {
                account_id: "a1".into(),
                folder_id: folder,
                uid,
                message_id: Some(format!("<{uid}@example.com>")),
                subject: Some(subject.into()),
                from_name: Some("Me".into()),
                from_addr: Some("me@example.com".into()),
                snippet: Some(format!("Opening line of {uid}")),
                date,
                ..Default::default()
            };
            let mut add = |m: NewMessage| {
                insert_message(conn, &m).map(|r| r.expect("message inserted"))
            };
            // A dense, older match (term in subject *and* sender — bm25's
            // favourite).
            let (dense, _) = add(NewMessage {
                from_name: Some("Acmebank".into()),
                from_addr: Some("info@acmebank.example".into()),
                ..msg(inbox, 1, 100, "Acmebank statement")
            })?;
            // The sender's address matches, their name doesn't.
            let (sender, _) = add(NewMessage {
                from_name: Some("Dana Desk".into()),
                from_addr: Some("desk@acmebank.example".into()),
                ..msg(inbox, 2, 300, "Your card")
            })?;
            // Two replies of one conversation.
            let (old_reply, thread) = add(msg(inbox, 3, 200, "Re: Acmebank account"))?;
            let (new_reply, _) = add(msg(inbox, 4, 400, "Re: Acmebank account"))?;
            add(msg(inbox, 5, 500, "Lunch"))?;
            // Mail we sent: the match is in a recipient's address.
            let (outgoing, _) = add(NewMessage {
                to_addrs: vec![
                    Address { name: Some("Pat".into()), addr: "pat@example.com".into() },
                    Address { name: Some("Ola Officer".into()), addr: "ola@acmebank.example".into() },
                ],
                ..msg(sent, 6, 550, "Documents")
            })?;
            // Newest of all: the term only in the body.
            let (in_body, _) = add(msg(inbox, 7, 600, "Hello"))?;
            conn.execute(
                "UPDATE messages SET thread_id = ?1 WHERE id = ?2",
                rusqlite::params![thread, new_reply],
            )?;
            crate::db::bodies::set_body(
                conn,
                in_body,
                None,
                Some("Hi!

The wire from Acmebank arrived."),
                "Hi! The wire…",
                &[],
            )?;

            let q = super::build_fts_query("acmeb").unwrap();
            let terms = vec!["acmeb".to_string()];
            let hits = super::search_hits(conn, &q, &terms, 10, Some("a1"))?;
            let ids: Vec<i64> = hits.iter().map(|h| h.message_id).collect();
            // Newest first, the thread once (via its newest message), no
            // unrelated mail.
            assert_eq!(ids, vec![in_body, outgoing, new_reply, sender, dense]);
            assert!(!ids.contains(&old_reply));
            let by_id = |id| hits.iter().find(|h| h.message_id == id).unwrap();

            // Body-only match: the second line shows where it was found.
            assert_eq!(
                by_id(in_body).preview.as_deref(),
                Some("Hi! The wire from Acmebank arrived.")
            );
            // Sent mail names the one recipient that matched, by the address
            // that matched.
            assert_eq!(by_id(outgoing).who, "ola@acmebank.example");
            assert_eq!(by_id(outgoing).folder_role.as_deref(), Some("sent"));
            // An address-only sender match shows the address.
            assert_eq!(by_id(sender).who, "desk@acmebank.example");
            // A name match keeps the name.
            assert_eq!(by_id(dense).who, "Acmebank");
            // A visible match leaves the second line to the opening line.
            assert_eq!(by_id(dense).preview.as_deref(), Some("Opening line of 1"));
            assert_eq!(by_id(new_reply).folder_role.as_deref(), Some("inbox"));

            // The limit counts conversations, not messages.
            let ids: Vec<i64> = super::search_hits(conn, &q, &terms, 2, None)?
                .into_iter()
                .map(|h| h.message_id)
                .collect();
            assert_eq!(ids, vec![in_body, outgoing]);
            Ok(())
        })
        .unwrap();
    }
}

#[cfg(test)]
mod excerpt_tests {
    use super::{excerpt, find_term, fold};

    fn terms(words: &[&str]) -> Vec<Vec<char>> {
        words
            .iter()
            .map(|w| w.chars().map(fold).collect())
            .collect()
    }

    #[test]
    fn matches_word_prefixes_ignoring_case_and_diacritics() {
        let t = terms(&["racun"]);
        assert_eq!(find_term("Otvaranje Računa", &t), Some(10));
        // inside a word is not a token prefix — FTS wouldn't have matched there
        assert_eq!(find_term("preracun", &t), None);
        // address parts are separate tokens
        assert_eq!(
            find_term("desk@acmebank.example", &terms(&["acme"])),
            Some(5)
        );
    }

    #[test]
    fn cuts_a_one_line_window_around_the_match() {
        let body = format!(
            "{}\n\nPlease find the Acmebank\nstatement attached. {}",
            "intro words ".repeat(10),
            "tail ".repeat(50)
        );
        let got = excerpt(&body, &terms(&["acmeb"])).unwrap();
        assert!(got.starts_with('…') && got.ends_with('…'), "{got}");
        assert!(got.contains("Please find the Acmebank statement"), "{got}");
        assert!(!got.contains('\n'));
        // opens on a word boundary
        assert!(got[3..].starts_with(|c: char| c.is_alphanumeric()), "{got}");
        assert_eq!(excerpt("nothing here", &terms(&["acmeb"])), None);
    }
}

#[cfg(test)]
mod tests {
    use super::{build_fts_query, build_fts_query_any};

    #[test]
    fn builds_prefix_queries() {
        assert_eq!(
            build_fts_query("hello world"),
            Some("\"hello\"* \"world\"*".into())
        );
        assert_eq!(build_fts_query("  "), None);
        // embedded quotes can't break out of the term
        assert_eq!(build_fts_query("a\"b"), Some("\"ab\"*".into()));
    }

    #[test]
    fn builds_any_queries() {
        assert_eq!(
            build_fts_query_any("hello world"),
            Some("\"hello\"* OR \"world\"*".into())
        );
        // fewer than two terms: OR would equal AND, so no fallback query
        assert_eq!(build_fts_query_any("hello"), None);
        assert_eq!(build_fts_query_any("  "), None);
    }
}
