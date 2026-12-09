//! Message bodies, attachments, and local (optimistic) mutations.

use super::models::{Address, AttachmentMeta, MessageMeta, ThreadDetail};
use super::queries::{self, addresses_from_json};
use crate::mail::threading;
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::{HashMap, HashSet};

pub struct StoredAttachment {
    pub filename: Option<String>,
    pub mime_type: Option<String>,
    pub size: i64,
    pub content_id: Option<String>,
    pub is_inline: bool,
    pub cache_path: String,
}

/// Persist a fetched body: html/text, snippet, attachment rows, FTS body.
///
/// `body_state` lands on 1 when there is something to read and 2 when the
/// message parsed to nothing. The distinction is what keeps a bad parse from
/// latching: [`body_state`] reports a legacy 1-with-no-body as "not fetched", so
/// it is tried once more, while a 2 is a settled answer and never refetched.
pub fn set_body(
    conn: &mut Connection,
    message_pk: i64,
    html: Option<&str>,
    text: Option<&str>,
    snippet: &str,
    attachments: &[StoredAttachment],
) -> rusqlite::Result<()> {
    let tx = conn.transaction()?;
    tx.execute(
        "INSERT INTO message_bodies (message_id, body_html, body_text)
         VALUES (?1, ?2, ?3)
         ON CONFLICT(message_id) DO UPDATE SET body_html = excluded.body_html,
                                               body_text = excluded.body_text",
        params![message_pk, html, text],
    )?;
    let has_body = html.is_some_and(|h| !h.is_empty()) || text.is_some_and(|t| !t.is_empty());
    tx.execute(
        "UPDATE messages SET body_state = ?4, has_attachments = ?2,
                             snippet = CASE WHEN snippet IS NULL OR snippet = '' THEN ?3 ELSE snippet END
         WHERE id = ?1",
        params![
            message_pk,
            attachments.iter().any(|a| !a.is_inline),
            snippet,
            if has_body { 1 } else { 2 }
        ],
    )?;
    tx.execute(
        "DELETE FROM attachments WHERE message_id = ?1",
        params![message_pk],
    )?;
    for a in attachments {
        tx.execute(
            "INSERT INTO attachments (message_id, part_id, filename, mime_type, size, content_id, is_inline, cache_path)
             VALUES (?1, '', ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                message_pk,
                a.filename,
                a.mime_type,
                a.size,
                a.content_id,
                a.is_inline,
                a.cache_path
            ],
        )?;
    }
    if let Some(text) = text {
        queries::fts_index_body(&tx, message_pk, text)?;
    }
    // Refresh the owning thread's snippet.
    let thread_id: Option<i64> = tx
        .query_row(
            "SELECT thread_id FROM messages WHERE id = ?1",
            params![message_pk],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    if let Some(tid) = thread_id {
        threading::recompute_thread(&tx, tid)?;
    }
    tx.commit()
}

/// Optimistically mirror an edited server draft onto its local message row so
/// the list and a reopen show the new content before the write-back to the IMAP
/// Drafts folder lands. Overwrites subject/snippet/body (drafts are plain text,
/// so the HTML body is cleared) and keeps FTS + the thread snippet coherent.
pub fn patch_local_draft(
    conn: &mut Connection,
    message_id: i64,
    subject: &str,
    body: &str,
) -> rusqlite::Result<()> {
    let snippet: String = body.split_whitespace().collect::<Vec<_>>().join(" ");
    let snippet: String = snippet.chars().take(200).collect();
    let tx = conn.transaction()?;
    tx.execute(
        "UPDATE messages SET subject = ?2, snippet = ?3 WHERE id = ?1",
        params![message_id, subject, snippet],
    )?;
    tx.execute(
        "INSERT INTO message_bodies (message_id, body_html, body_text)
         VALUES (?1, NULL, ?2)
         ON CONFLICT(message_id) DO UPDATE SET body_html = NULL, body_text = excluded.body_text",
        params![message_id, body],
    )?;
    queries::fts_index_body(&tx, message_id, body)?;
    let thread_id: Option<i64> = tx
        .query_row(
            "SELECT thread_id FROM messages WHERE id = ?1",
            params![message_id],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    if let Some(tid) = thread_id {
        threading::recompute_thread(&tx, tid)?;
    }
    tx.commit()
}

pub fn get_body(
    conn: &Connection,
    message_pk: i64,
) -> rusqlite::Result<Option<(Option<String>, Option<String>)>> {
    conn.query_row(
        "SELECT body_html, body_text FROM message_bodies WHERE message_id = ?1",
        params![message_pk],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .optional()
}

/// A cached AI translation of a body, in the same `(html, text)` shape the
/// render path already understands — so it can stand in for the original and go
/// through exactly the same sanitize and image-policy pipeline.
pub struct Translation {
    pub html: Option<String>,
    pub text: Option<String>,
    /// Translated subject line, shown as the pane's heading.
    pub subject: Option<String>,
    /// Part of the message is still in its original language: either it outran
    /// one request's budget, or the reply came back short of the segments it was
    /// asked for.
    pub truncated: bool,
}

pub fn get_translation(
    conn: &Connection,
    message_pk: i64,
    lang: &str,
) -> rusqlite::Result<Option<Translation>> {
    conn.query_row(
        "SELECT body_html, body_text, subject, truncated FROM message_translations
         WHERE message_id = ?1 AND lang = ?2",
        params![message_pk, lang],
        |r| {
            Ok(Translation {
                html: r.get(0)?,
                text: r.get(1)?,
                subject: r.get(2)?,
                truncated: r.get::<_, i64>(3)? != 0,
            })
        },
    )
    .optional()
}

pub fn set_translation(
    conn: &Connection,
    message_pk: i64,
    lang: &str,
    translation: &Translation,
) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO message_translations (message_id, lang, body_html, body_text, subject,
                                           truncated, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, unixepoch())
         ON CONFLICT(message_id, lang) DO UPDATE SET body_html = excluded.body_html,
                                                     body_text = excluded.body_text,
                                                     subject   = excluded.subject,
                                                     truncated = excluded.truncated,
                                                     created_at = excluded.created_at",
        params![
            message_pk,
            lang,
            translation.html,
            translation.text,
            translation.subject,
            translation.truncated as i64
        ],
    )?;
    Ok(())
}

/// 0 = no body cached, 1 = cached, 2 = fetched and there was nothing to show.
///
/// Rows written before [`set_body`] learned to tell 1 from 2 can claim a body
/// they do not have — a parse that came out empty used to be indistinguishable
/// from a real one, and nothing ever fetched them again. Report those as 0 so
/// they get one more chance; a genuine 2 stays put.
pub fn body_state(conn: &Connection, message_pk: i64) -> rusqlite::Result<Option<i64>> {
    conn.query_row(
        "SELECT CASE
                  WHEN m.body_state = 1
                   AND coalesce(length(b.body_html), 0) = 0
                   AND coalesce(length(b.body_text), 0) = 0
                  THEN 0 ELSE m.body_state END
           FROM messages m LEFT JOIN message_bodies b ON b.message_id = m.id
          WHERE m.id = ?1",
        params![message_pk],
        |r| r.get(0),
    )
    .optional()
}

pub fn list_attachments(
    conn: &Connection,
    message_pk: i64,
) -> rusqlite::Result<Vec<AttachmentMeta>> {
    let mut stmt = conn.prepare_cached(
        "SELECT id, message_id, filename, mime_type, size, is_inline
         FROM attachments WHERE message_id = ?1 AND is_inline = 0 ORDER BY id",
    )?;
    let rows = stmt
        .query_map(params![message_pk], |r| {
            Ok(AttachmentMeta {
                id: r.get(0)?,
                message_id: r.get(1)?,
                filename: r.get(2)?,
                mime_type: r.get(3)?,
                size: r.get::<_, Option<i64>>(4)?.unwrap_or(0),
                is_inline: r.get(5)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// A non-inline attachment with its on-disk cache path — enough for the AI
/// layer to read the bytes and extract/attach content.
pub struct AttachmentContent {
    pub filename: Option<String>,
    pub mime_type: Option<String>,
    pub size: i64,
    pub cache_path: Option<String>,
}

/// Real (non-inline) attachments of a message, with cache paths. Inline `cid:`
/// parts (email logos etc.) are excluded — same filter as `list_attachments`.
pub fn list_attachment_files(
    conn: &Connection,
    message_pk: i64,
) -> rusqlite::Result<Vec<AttachmentContent>> {
    let mut stmt = conn.prepare_cached(
        "SELECT filename, mime_type, size, cache_path
         FROM attachments WHERE message_id = ?1 AND is_inline = 0 ORDER BY id",
    )?;
    let rows = stmt
        .query_map(params![message_pk], |r| {
            Ok(AttachmentContent {
                filename: r.get(0)?,
                mime_type: r.get(1)?,
                size: r.get::<_, Option<i64>>(2)?.unwrap_or(0),
                cache_path: r.get(3)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

pub struct AttachmentFile {
    pub filename: Option<String>,
    pub mime_type: Option<String>,
    pub cache_path: Option<String>,
}

pub fn get_attachment(conn: &Connection, id: i64) -> rusqlite::Result<Option<AttachmentFile>> {
    conn.query_row(
        "SELECT filename, mime_type, cache_path FROM attachments WHERE id = ?1",
        params![id],
        |r| {
            Ok(AttachmentFile {
                filename: r.get(0)?,
                mime_type: r.get(1)?,
                cache_path: r.get(2)?,
            })
        },
    )
    .optional()
}

pub fn get_attachment_by_cid(
    conn: &Connection,
    message_pk: i64,
    content_id: &str,
) -> rusqlite::Result<Option<AttachmentFile>> {
    conn.query_row(
        "SELECT filename, mime_type, cache_path FROM attachments
         WHERE message_id = ?1 AND content_id = ?2 COLLATE NOCASE
         -- Exact spelling first: two parts may differ only in case.
         ORDER BY content_id = ?2 DESC, id
         LIMIT 1",
        params![message_pk, content_id],
        |r| {
            Ok(AttachmentFile {
                filename: r.get(0)?,
                mime_type: r.get(1)?,
                cache_path: r.get(2)?,
            })
        },
    )
    .optional()
}

fn row_to_meta(r: &rusqlite::Row) -> rusqlite::Result<MessageMeta> {
    let to_json: Option<String> = r.get(6)?;
    let cc_json: Option<String> = r.get(7)?;
    let list_unsubscribe: Option<String> = r.get(14)?;
    Ok(MessageMeta {
        id: r.get(0)?,
        folder_id: r.get(1)?,
        thread_id: r.get(2)?,
        subject: r.get::<_, Option<String>>(3)?.unwrap_or_default(),
        from: Address {
            name: r.get(4)?,
            addr: r.get::<_, Option<String>>(5)?.unwrap_or_default(),
        },
        to: addresses_from_json(to_json.as_deref()),
        cc: addresses_from_json(cc_json.as_deref()),
        date: r.get(8)?,
        snippet: r.get::<_, Option<String>>(9)?.unwrap_or_default(),
        is_read: r.get(10)?,
        is_starred: r.get(11)?,
        has_attachments: r.get(12)?,
        body_state: r.get(13)?,
        can_unsubscribe: list_unsubscribe.is_some(),
    })
}

/// All messages of a thread, oldest first, deduplicated by Message-ID
/// (Gmail label folders store copies of the same message under several
/// mailboxes).
pub fn get_thread(conn: &Connection, thread_id: i64) -> rusqlite::Result<Option<ThreadDetail>> {
    let mut stmt = conn.prepare_cached(
        "SELECT id, folder_id, thread_id, subject, from_name, from_addr, to_addrs, cc_addrs,
                date, snippet, is_read, is_starred, has_attachments, body_state,
                list_unsubscribe, list_unsubscribe_one_click, message_id
         FROM messages WHERE thread_id = ?1 ORDER BY date, id",
    )?;
    let mut seen: HashSet<String> = HashSet::new();
    let mut messages = Vec::new();
    let rows = stmt.query_map(params![thread_id], |r| {
        let meta = row_to_meta(r)?;
        let msgid: Option<String> = r.get(16)?;
        Ok((meta, msgid))
    })?;
    for row in rows {
        let (meta, msgid) = row?;
        let key = msgid.unwrap_or_else(|| format!("pk:{}", meta.id));
        if seen.insert(key) {
            messages.push(meta);
        }
    }
    if messages.is_empty() {
        return Ok(None);
    }
    let subject = messages
        .last()
        .map(|m| m.subject.clone())
        .unwrap_or_default();
    Ok(Some(ThreadDetail {
        id: thread_id,
        subject,
        messages,
    }))
}

/// Message ids → their (folder, account, imap uid) coordinates, grouped per
/// folder. Resolved at enqueue time because the local rows may disappear
/// right after (archive/delete are optimistic).
pub struct FolderUids {
    pub account_id: String,
    pub folder_id: i64,
    pub imap_name: String,
    pub uids: Vec<u32>,
}

pub fn resolve_uids(conn: &Connection, message_ids: &[i64]) -> rusqlite::Result<Vec<FolderUids>> {
    let mut by_folder: HashMap<i64, FolderUids> = HashMap::new();
    let mut stmt = conn.prepare_cached(
        "SELECT m.folder_id, m.account_id, f.imap_name, m.uid
         FROM messages m JOIN folders f ON f.id = m.folder_id
         WHERE m.id = ?1",
    )?;
    for id in message_ids {
        let row: Option<(i64, String, String, u32)> = stmt
            .query_row(params![id], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })
            .optional()?;
        if let Some((folder_id, account_id, imap_name, uid)) = row {
            by_folder
                .entry(folder_id)
                .or_insert_with(|| FolderUids {
                    account_id,
                    folder_id,
                    imap_name,
                    uids: Vec::new(),
                })
                .uids
                .push(uid);
        }
    }
    Ok(by_folder.into_values().collect())
}

/// Optimistic flag change. Returns affected thread + folder ids.
pub fn set_flag_local(
    conn: &mut Connection,
    message_ids: &[i64],
    flag: &str, // 'seen' | 'flagged'
    on: bool,
) -> rusqlite::Result<()> {
    let column = match flag {
        "seen" => "is_read",
        _ => "is_starred",
    };
    let tx = conn.transaction()?;
    let mut threads = HashSet::new();
    let mut folders = HashSet::new();
    for id in message_ids {
        tx.execute(
            &format!("UPDATE messages SET {column} = ?2 WHERE id = ?1"),
            params![id, on],
        )?;
        let row: Option<(Option<i64>, i64)> = tx
            .query_row(
                "SELECT thread_id, folder_id FROM messages WHERE id = ?1",
                params![id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        if let Some((tid, fid)) = row {
            if let Some(tid) = tid {
                threads.insert(tid);
            }
            folders.insert(fid);
        }
    }
    for tid in threads {
        threading::recompute_thread(&tx, tid)?;
    }
    for fid in folders {
        queries::recompute_folder_unread(&tx, fid)?;
    }
    tx.commit()
}

/// Optimistic removal (archive/delete). Deletes local rows and cleans FTS;
/// the server catches up via the ops queue.
pub fn remove_messages_local(conn: &mut Connection, message_ids: &[i64]) -> rusqlite::Result<()> {
    let tx = conn.transaction()?;
    let mut threads = HashSet::new();
    let mut folders = HashSet::new();
    for id in message_ids {
        let row: Option<(Option<i64>, i64)> = tx
            .query_row(
                "SELECT thread_id, folder_id FROM messages WHERE id = ?1",
                params![id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((tid, fid)) = row else { continue };
        tx.execute("DELETE FROM messages_fts WHERE rowid = ?1", params![id])?;
        tx.execute("DELETE FROM messages WHERE id = ?1", params![id])?;
        if let Some(tid) = tid {
            threads.insert(tid);
        }
        folders.insert(fid);
    }
    for tid in threads {
        threading::recompute_thread(&tx, tid)?;
    }
    for fid in folders {
        queries::recompute_folder_unread(&tx, fid)?;
    }
    tx.commit()
}

/// Cache path of the calendar part of a message, if any. Prefers the true
/// `text/calendar` MIME part over `.ics` file attachments from odd senders.
pub fn find_calendar_part(conn: &Connection, message_pk: i64) -> rusqlite::Result<Option<String>> {
    conn.query_row(
        "SELECT cache_path FROM attachments
         WHERE message_id = ?1
           AND (mime_type LIKE 'text/calendar%' OR mime_type = 'application/ics'
                OR filename LIKE '%.ics')
         ORDER BY (mime_type LIKE 'text/calendar%') DESC LIMIT 1",
        params![message_pk],
        |r| r.get(0),
    )
    .optional()
}

/// The user's stored RSVP ('ACCEPTED' | 'DECLINED' | 'TENTATIVE') for an event.
pub fn get_rsvp(
    conn: &Connection,
    account_id: &str,
    event_uid: &str,
) -> rusqlite::Result<Option<String>> {
    conn.query_row(
        "SELECT partstat FROM invite_rsvps WHERE account_id = ?1 AND event_uid = ?2",
        params![account_id, event_uid],
        |r| r.get(0),
    )
    .optional()
}

pub fn upsert_rsvp(
    conn: &Connection,
    account_id: &str,
    event_uid: &str,
    partstat: &str,
    sequence: i64,
) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO invite_rsvps (account_id, event_uid, partstat, sequence, responded_at)
         VALUES (?1, ?2, ?3, ?4, unixepoch())
         ON CONFLICT(account_id, event_uid) DO UPDATE SET
           partstat = excluded.partstat, sequence = excluded.sequence,
           responded_at = excluded.responded_at",
        params![account_id, event_uid, partstat, sequence],
    )?;
    Ok(())
}

/// Drop a stored RSVP answer — used to undo an optimistic response whose
/// reply email failed to send after all retries.
pub fn delete_rsvp(conn: &Connection, account_id: &str, event_uid: &str) -> rusqlite::Result<()> {
    conn.execute(
        "DELETE FROM invite_rsvps WHERE account_id = ?1 AND event_uid = ?2",
        params![account_id, event_uid],
    )?;
    Ok(())
}

pub fn enqueue_op(
    conn: &Connection,
    account_id: &str,
    kind: &str,
    payload: &serde_json::Value,
) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO pending_ops (account_id, kind, payload, created_at)
         VALUES (?1, ?2, ?3, unixepoch())",
        params![account_id, kind, payload.to_string()],
    )?;
    Ok(())
}

#[cfg(test)]
mod translation_tests {
    use super::*;
    use crate::db::Db;

    pub(super) fn seed_message(conn: &Connection) -> i64 {
        conn.execute(
            "INSERT INTO accounts (id, email, provider, imap_host, smtp_host, created_at)
             VALUES ('a1', 'me@example.com', 'custom', 'imap.example.com', 'smtp.example.com', 0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO folders (account_id, imap_name, role, display_name, unread_count,
                                  sort_order)
             VALUES ('a1', 'INBOX', 'inbox', 'Inbox', 0, 0)",
            [],
        )
        .unwrap();
        let folder: i64 = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO messages (account_id, folder_id, uid, date, is_read, is_starred,
                                   has_attachments, body_state)
             VALUES ('a1', ?1, 1, 0, 0, 0, 0, 1)",
            params![folder],
        )
        .unwrap();
        conn.last_insert_rowid()
    }

    #[test]
    fn round_trips_and_overwrites() {
        let db = Db::open_in_memory().unwrap();
        db.with(|conn| {
            let id = seed_message(conn);
            set_translation(
                conn,
                id,
                "ru",
                &Translation {
                    html: Some("<p>Привет</p>".into()),
                    text: None,
                    subject: Some("Тема".into()),
                    truncated: true,
                },
            )?;

            let got = get_translation(conn, id, "ru")?.expect("cached");
            assert_eq!(got.html.as_deref(), Some("<p>Привет</p>"));
            assert_eq!(got.subject.as_deref(), Some("Тема"));
            assert!(got.truncated);
            assert!(get_translation(conn, id, "de")?.is_none());

            // Re-translating replaces rather than failing on the primary key.
            set_translation(
                conn,
                id,
                "ru",
                &Translation {
                    html: Some("<p>Здравствуйте</p>".into()),
                    text: None,
                    subject: None,
                    truncated: false,
                },
            )?;
            let got = get_translation(conn, id, "ru")?.expect("cached");
            assert_eq!(got.html.as_deref(), Some("<p>Здравствуйте</p>"));
            assert_eq!(got.subject, None);
            assert!(!got.truncated);
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn goes_away_with_the_message() {
        let db = Db::open_in_memory().unwrap();
        db.with(|conn| {
            let id = seed_message(conn);
            set_translation(
                conn,
                id,
                "ru",
                &Translation {
                    html: None,
                    text: Some("Привет".into()),
                    subject: None,
                    truncated: false,
                },
            )?;
            conn.execute("DELETE FROM messages WHERE id = ?1", params![id])?;
            assert!(get_translation(conn, id, "ru")?.is_none());
            Ok(())
        })
        .unwrap();
    }
}

#[cfg(test)]
mod cid_tests {
    use super::*;
    use crate::db::Db;

    #[test]
    fn finds_an_inline_part_whatever_the_case_of_its_content_id() {
        let db = Db::open_in_memory().unwrap();
        db.with(|conn| {
            let id = translation_tests::seed_message(conn);
            conn.execute(
                "INSERT INTO attachments (message_id, part_id, filename, mime_type, size,
                                          content_id, is_inline, cache_path)
                 VALUES (?1, '2', 'image001.png', 'image/png', 4,
                         '67BC238C@6FE36411.78FD156B00000000.png', 1, 'x.png')",
                params![id],
            )?;
            for cid in [
                "67BC238C@6FE36411.78FD156B00000000.png",
                "67bc238c@6fe36411.78fd156b00000000.png",
            ] {
                let got = get_attachment_by_cid(conn, id, cid)?.expect(cid);
                assert_eq!(got.cache_path.as_deref(), Some("x.png"));
            }
            assert!(get_attachment_by_cid(conn, id, "other@x")?.is_none());

            // Two parts differing only in case: each exact id gets its own part.
            for (cid, path) in [("Logo@example", "upper.png"), ("logo@example", "lower.png")] {
                conn.execute(
                    "INSERT INTO attachments (message_id, part_id, filename, mime_type, size,
                                              content_id, is_inline, cache_path)
                     VALUES (?1, ?2, 'logo.png', 'image/png', 4, ?2, 1, ?3)",
                    params![id, cid, path],
                )?;
            }
            for (cid, path) in [("Logo@example", "upper.png"), ("logo@example", "lower.png")] {
                let got = get_attachment_by_cid(conn, id, cid)?.expect(cid);
                assert_eq!(got.cache_path.as_deref(), Some(path), "{cid}");
            }
            Ok(())
        })
        .unwrap();
    }
}
