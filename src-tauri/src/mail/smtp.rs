//! Outgoing mail: MIME construction and SMTP submission via lettre.

use crate::db::drafts::Draft;
use crate::db::models::Account;
use crate::error::{Result, SkimError};
use crate::mail::imap_client::Credentials;
use lettre::address::Envelope;
use lettre::message::header::ContentType;
use lettre::message::{Attachment, Mailbox, Message, MultiPart, SinglePart};
use lettre::transport::smtp::authentication::{Credentials as SmtpCredentials, Mechanism};
use lettre::{Address, AsyncSmtpTransport, AsyncTransport, Tokio1Executor};

/// Parse a raw comma/semicolon-separated recipient string.
pub fn parse_recipients(raw: &str) -> Vec<String> {
    raw.split([',', ';'])
        .map(|s| s.trim())
        .filter(|s| s.contains('@'))
        .map(|s| s.to_string())
        .collect()
}

/// The `From:` mailbox for this account: `Jane Doe <jane@x.com>` once a display
/// name is known, a bare address until then.
fn from_mailbox(account: &Account) -> Result<Mailbox> {
    match &account.display_name {
        Some(name) if !name.is_empty() => format!("{} <{}>", name, account.email),
        _ => account.email.clone(),
    }
    .parse()
    .map_err(|e| SkimError::other("send", format!("invalid sender: {e}")))
}

/// What a signature contributes to a freshly created draft body.
///
/// The `-- ` line (dash, dash, space) is the RFC 3676 §4.3 delimiter every mail
/// client uses to tell a sign-off from the message: we add it here rather than
/// making the user type it, which also means [`crate::mail::parse::strip_quoted`]
/// recognizes our own signatures for free.
///
/// An unset or blank signature yields an empty string, so a user who never sets
/// one gets a composer byte-identical to the one before this existed.
pub fn signature_block(signature: Option<&str>) -> String {
    match signature.map(str::trim).filter(|s| !s.is_empty()) {
        Some(sig) => format!("\n\n-- \n{sig}"),
        None => String::new(),
    }
}

pub struct OutgoingRefs {
    pub in_reply_to: Option<String>,
    pub references: Vec<String>,
}

/// Build the RFC822 message for a draft. Returns the raw bytes so the same
/// payload can be submitted over SMTP and appended to the Sent folder.
///
/// `attachments` is a list of `(filename, mime_type, bytes)`. With none, the
/// message is a single text/plain part (unchanged from plain mail); with any,
/// it becomes a `multipart/mixed` of the body plus one part per file.
///
/// `message_id` overrides the RFC822 Message-ID (given without angle brackets);
/// pass `Some` to keep a stable identity when the same draft is saved back to
/// the IMAP Drafts folder and later sent, `None` to let lettre generate one.
///
/// `allow_empty_recipients` is `true` only when storing a draft in the Drafts
/// folder (a work-in-progress may legitimately have no `To` yet); the send path
/// keeps it `false` so a message can never be submitted without a recipient.
pub fn build_message(
    account: &Account,
    draft: &Draft,
    refs: &OutgoingRefs,
    attachments: &[(String, String, Vec<u8>)],
    message_id: Option<&str>,
    allow_empty_recipients: bool,
) -> Result<Vec<u8>> {
    let from = from_mailbox(account)?;

    let mut builder = Message::builder().from(from);

    let to = parse_recipients(&draft.to);
    let cc = parse_recipients(&draft.cc);
    let bcc = parse_recipients(&draft.bcc);
    if to.is_empty() && cc.is_empty() && bcc.is_empty() {
        if !allow_empty_recipients {
            return Err(SkimError::other("send", "no valid recipients"));
        }
        // lettre refuses to build a message with no destination at all. A
        // work-in-progress draft legitimately has none yet, so hand it a
        // throwaway envelope (used only for lettre's validation — the envelope
        // is not serialized, so no bogus To header reaches the stored draft).
        let self_addr = account
            .email
            .parse::<Address>()
            .map_err(|e| SkimError::other("send", format!("invalid sender: {e}")))?;
        let envelope = Envelope::new(Some(self_addr.clone()), vec![self_addr])
            .map_err(|e| SkimError::other("send", format!("cannot build message: {e}")))?;
        builder = builder.envelope(envelope);
    }
    for addr in &to {
        builder = builder.to(addr
            .parse()
            .map_err(|e| SkimError::other("send", format!("invalid recipient {addr}: {e}")))?);
    }
    for addr in &cc {
        builder = builder.cc(addr
            .parse()
            .map_err(|e| SkimError::other("send", format!("invalid recipient {addr}: {e}")))?);
    }
    for addr in &bcc {
        builder = builder.bcc(
            addr.parse()
                .map_err(|e| SkimError::other("send", format!("invalid recipient {addr}: {e}")))?,
        );
    }

    builder = builder.subject(&draft.subject);

    if let Some(mid) = message_id {
        // lettre uses the given value verbatim (unlike its auto-generated id,
        // which it wraps); our ids are stored bare, so add the angle brackets.
        let bare = mid.trim_matches(|c| c == '<' || c == '>');
        builder = builder.message_id(Some(format!("<{bare}>")));
    }

    if let Some(irt) = &refs.in_reply_to {
        builder = builder.in_reply_to(irt.clone());
    }
    if !refs.references.is_empty() {
        builder = builder.references(refs.references.join(" "));
    }

    let message = if attachments.is_empty() {
        // A real text/plain part, not `builder.body()`: that one emits neither
        // MIME-Version nor Content-Type, so receivers fall back to US-ASCII
        // and any non-ASCII text arrives as mojibake.
        builder.singlepart(SinglePart::plain(draft.body.clone()))
    } else {
        let mut multipart = MultiPart::mixed().singlepart(SinglePart::plain(draft.body.clone()));
        for (filename, mime_type, bytes) in attachments {
            let content_type = ContentType::parse(mime_type)
                .unwrap_or(ContentType::parse("application/octet-stream").unwrap());
            multipart = multipart
                .singlepart(Attachment::new(filename.clone()).body(bytes.clone(), content_type));
        }
        builder.multipart(multipart)
    }
    .map_err(|e| SkimError::other("send", format!("cannot build message: {e}")))?;
    Ok(message.formatted())
}

/// Build an iMIP RSVP message: text/plain + text/calendar (method=REPLY)
/// alternative, which organizers (Google, Outlook) auto-process.
pub fn build_calendar_reply(
    account: &Account,
    to: &str,
    subject: &str,
    text_body: &str,
    ics: &str,
) -> Result<Vec<u8>> {
    let from = from_mailbox(account)?;

    let calendar_type = ContentType::parse("text/calendar; charset=utf-8; method=REPLY")
        .map_err(|e| SkimError::other("send", format!("cannot build message: {e}")))?;
    let message = Message::builder()
        .from(from)
        .to(to
            .parse()
            .map_err(|e| SkimError::other("send", format!("invalid recipient {to}: {e}")))?)
        .subject(subject)
        .multipart(
            MultiPart::alternative()
                .singlepart(SinglePart::plain(text_body.to_string()))
                .singlepart(
                    SinglePart::builder()
                        .header(calendar_type)
                        .body(ics.to_string()),
                ),
        )
        .map_err(|e| SkimError::other("send", format!("cannot build message: {e}")))?;
    Ok(message.formatted())
}

/// Build a minimal unsubscribe email (RFC 2369 mailto: path): an empty-bodied
/// message to the list's unsubscribe address. Subject/recipient come from the
/// `List-Unsubscribe` header, so they are protocol values, not UI copy.
pub fn build_unsubscribe_mail(account: &Account, to: &str, subject: &str) -> Result<Vec<u8>> {
    let from = from_mailbox(account)?;

    let message = Message::builder()
        .from(from)
        .to(to
            .parse()
            .map_err(|e| SkimError::other("send", format!("invalid recipient {to}: {e}")))?)
        .subject(subject)
        .body(String::new())
        .map_err(|e| SkimError::other("send", format!("cannot build message: {e}")))?;
    Ok(message.formatted())
}

/// Port 465 is implicit TLS everywhere, so it outranks the stored setting: the
/// connect form lets the port be typed in but not the security mode, and
/// STARTTLS on 465 just hangs.
fn uses_implicit_tls(account: &Account) -> bool {
    account.smtp_port == 465 || account.smtp_security == "tls"
}

/// Submit raw MIME over SMTP.
pub async fn send(account: &Account, credentials: &Credentials, raw: &[u8]) -> Result<()> {
    let mut builder = if uses_implicit_tls(account) {
        AsyncSmtpTransport::<Tokio1Executor>::relay(&account.smtp_host)
    } else {
        AsyncSmtpTransport::<Tokio1Executor>::starttls_relay(&account.smtp_host)
    }
    .map_err(|e| SkimError::other("send", format!("SMTP setup failed: {e}")))?
    .port(account.smtp_port);

    builder = match credentials {
        Credentials::Password(password) => builder.credentials(SmtpCredentials::new(
            account.login_user().to_string(),
            password.clone(),
        )),
        Credentials::OauthToken(token) => builder
            .credentials(SmtpCredentials::new(
                account.login_user().to_string(),
                token.clone(),
            ))
            .authentication(vec![Mechanism::Xoauth2]),
    };

    let transport = builder.build();

    let envelope = envelope_from_raw(account, raw)?;
    tokio::time::timeout(
        std::time::Duration::from_secs(60),
        transport.send_raw(&envelope, raw),
    )
    .await
    .map_err(|_| SkimError::other("network", "SMTP send timed out"))?
    .map_err(map_smtp_error)?;
    Ok(())
}

fn envelope_from_raw(account: &Account, raw: &[u8]) -> Result<lettre::address::Envelope> {
    // Re-parse recipients out of the built message headers.
    let parsed = mail_parser::MessageParser::default()
        .parse_headers(raw)
        .ok_or_else(|| SkimError::other("send", "cannot parse outgoing message"))?;
    let mut rcpt = Vec::new();
    for header in [parsed.to(), parsed.cc(), parsed.bcc()]
        .into_iter()
        .flatten()
    {
        match header {
            mail_parser::Address::List(list) => {
                for a in list {
                    if let Some(addr) = &a.address {
                        rcpt.push(
                            addr.parse()
                                .map_err(|e| SkimError::other("send", format!("{e}")))?,
                        );
                    }
                }
            }
            mail_parser::Address::Group(groups) => {
                for g in groups {
                    for a in &g.addresses {
                        if let Some(addr) = &a.address {
                            rcpt.push(
                                addr.parse()
                                    .map_err(|e| SkimError::other("send", format!("{e}")))?,
                            );
                        }
                    }
                }
            }
        }
    }
    let from = account
        .email
        .parse()
        .map_err(|e| SkimError::other("send", format!("{e}")))?;
    lettre::address::Envelope::new(Some(from), rcpt)
        .map_err(|e| SkimError::other("send", format!("{e}")))
}

fn map_smtp_error(e: lettre::transport::smtp::Error) -> SkimError {
    let msg = e.to_string();
    if e.is_permanent() {
        SkimError::other("send", format!("server rejected the message: {msg}"))
    } else if e.is_client() || e.is_response() {
        SkimError::other("send", msg)
    } else {
        SkimError::other("network", msg)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn account() -> Account {
        Account {
            id: "acct".into(),
            email: "me@example.com".into(),
            imap_user: None,
            display_name: Some("Me".into()),
            provider: "generic".into(),
            imap_host: "imap.example.com".into(),
            imap_port: 993,
            smtp_host: "smtp.example.com".into(),
            smtp_port: 587,
            smtp_security: "tls".into(),
            auth_kind: "password".into(),
            signature: None,
        }
    }

    #[test]
    fn port_465_is_implicit_tls_whatever_was_stored() {
        let with = |port, security: &str| Account {
            smtp_port: port,
            smtp_security: security.into(),
            ..account()
        };
        assert!(uses_implicit_tls(&with(465, "starttls")));
        assert!(uses_implicit_tls(&with(465, "tls")));
        assert!(uses_implicit_tls(&with(2465, "tls")));
        assert!(!uses_implicit_tls(&with(587, "starttls")));
    }

    fn draft() -> Draft {
        Draft {
            id: 1,
            account_id: "acct".into(),
            reply_to_message_id: None,
            mode: "new".into(),
            to: "you@example.com".into(),
            cc: String::new(),
            bcc: String::new(),
            subject: "Hi".into(),
            body: "Body text".into(),
            origin_message_id: None,
        }
    }

    fn no_refs() -> OutgoingRefs {
        OutgoingRefs {
            in_reply_to: None,
            references: Vec::new(),
        }
    }

    #[test]
    fn plain_message_has_no_multipart() {
        let raw = build_message(&account(), &draft(), &no_refs(), &[], None, false).unwrap();
        let text = String::from_utf8_lossy(&raw);
        assert!(!text.to_ascii_lowercase().contains("multipart/mixed"));
        assert!(text.contains("Body text"));
    }

    #[test]
    fn plain_message_declares_utf8_and_round_trips() {
        let mut d = draft();
        d.body = "Perdoneu, però no sé si és gràfic. 你好，世界".into();
        let raw = build_message(&account(), &d, &no_refs(), &[], None, false).unwrap();
        let text = String::from_utf8_lossy(&raw).to_ascii_lowercase();
        assert!(text.contains("mime-version: 1.0"), "{text}");
        assert!(text.contains("charset=utf-8"), "{text}");
        let parsed = mail_parser::MessageParser::default()
            .parse(&raw)
            .expect("parsable message");
        assert_eq!(parsed.body_text(0).as_deref(), Some(d.body.as_str()));
    }

    #[test]
    fn attachment_produces_multipart_with_file() {
        let attachments = vec![(
            "report.txt".to_string(),
            "text/plain".to_string(),
            b"hello attachment".to_vec(),
        )];
        let raw =
            build_message(&account(), &draft(), &no_refs(), &attachments, None, false).unwrap();
        let text = String::from_utf8_lossy(&raw);
        assert!(text.to_ascii_lowercase().contains("multipart/mixed"));
        // The filename appears in the Content-Disposition of the attachment part.
        assert!(text.contains("report.txt"));
        assert!(text.contains("Body text"));
    }

    #[test]
    fn bad_mime_falls_back_to_octet_stream() {
        let attachments = vec![(
            "blob.bin".to_string(),
            "not a mime type".to_string(),
            vec![0u8, 1, 2, 3],
        )];
        // Must not panic on an unparseable MIME type.
        let raw =
            build_message(&account(), &draft(), &no_refs(), &attachments, None, false).unwrap();
        let text = String::from_utf8_lossy(&raw);
        assert!(text.contains("blob.bin"));
    }

    #[test]
    fn message_id_override_is_used() {
        let raw = build_message(
            &account(),
            &draft(),
            &no_refs(),
            &[],
            Some("skim-abc@example.com"),
            false,
        )
        .unwrap();
        let text = String::from_utf8_lossy(&raw);
        // lettre wraps the id in angle brackets on the Message-ID header line.
        assert!(text.contains("<skim-abc@example.com>"));
    }

    #[test]
    fn empty_recipients_rejected_unless_allowed() {
        let mut d = draft();
        d.to = String::new();
        // The send path refuses a recipient-less message.
        assert!(build_message(&account(), &d, &no_refs(), &[], None, false).is_err());
        // Saving to the Drafts folder allows it (work-in-progress, no To yet).
        let raw = build_message(&account(), &d, &no_refs(), &[], None, true).unwrap();
        let text = String::from_utf8_lossy(&raw);
        assert!(text.contains("Body text"));
        // The throwaway envelope must not leak a To header into the draft.
        assert!(!text.contains("To:"));
    }

    #[test]
    fn from_header_carries_the_display_name() {
        let mailbox = from_mailbox(&account()).expect("valid sender");
        assert_eq!(mailbox.to_string(), "Me <me@example.com>");
    }

    #[test]
    fn from_header_is_a_bare_address_without_a_name() {
        let mut a = account();
        a.display_name = None;
        assert_eq!(
            from_mailbox(&a).expect("valid sender").to_string(),
            "me@example.com"
        );
        // An empty string is the same "no name" as NULL, never `<> me@…`.
        a.display_name = Some(String::new());
        assert_eq!(
            from_mailbox(&a).expect("valid sender").to_string(),
            "me@example.com"
        );
    }

    #[test]
    fn signature_block_is_empty_when_there_is_no_signature() {
        assert_eq!(signature_block(None), "");
        assert_eq!(signature_block(Some("")), "");
        assert_eq!(signature_block(Some("   \t ")), "");
    }

    #[test]
    fn signature_block_leads_with_the_sigdash() {
        assert_eq!(signature_block(Some("Jane")), "\n\n-- \nJane");
        // Surrounding whitespace is the composer's business, not the wire's.
        assert_eq!(signature_block(Some("  Jane  ")), "\n\n-- \nJane");
    }
}
