// Shared types mirroring the Rust IPC surface.

export interface Account {
  id: string;
  email: string;
  /** IMAP/SMTP login when it differs from `email`. Null means use the email. */
  imapUser: string | null;
  displayName: string | null;
  provider: string;
  imapHost: string;
  imapPort: number;
  smtpHost: string;
  smtpPort: number;
  smtpSecurity: string;
  authKind: string;
  /** Sign-off appended to mail from this account, without the "-- " delimiter. */
  signature: string | null;
}

export interface ServerPreset {
  provider: string;
  imapHost: string;
  imapPort: number;
  smtpHost: string;
  smtpPort: number;
  smtpSecurity: string;
  needsAppPassword: boolean;
  supportsOauth: boolean;
}

export interface Folder {
  id: number;
  accountId: string;
  imapName: string;
  role: string | null;
  displayName: string;
  unreadCount: number;
  sortOrder: number;
  /** The server's hierarchy separator — how `displayName` splits into a path.
   *  Absent (mocks) or null (before the first sync) means "/". */
  delimiter?: string | null;
}

export interface ThreadRow {
  id: number;
  /** Set only in flat (ungrouped) mode: the specific message this row is. */
  messageId?: number | null;
  /** The mailbox this row belongs to — the unified view badges rows by it. */
  accountId: string;
  fromName: string;
  fromAddr: string;
  subject: string;
  snippet: string;
  date: number; // unix seconds
  isRead: boolean;
  isStarred: boolean;
  hasAttachments: boolean;
  messageCount: number;
}

export interface Address {
  name: string | null;
  addr: string;
}

export interface MessageMeta {
  id: number;
  folderId: number;
  threadId: number | null;
  subject: string;
  from: Address;
  to: Address[];
  cc: Address[];
  date: number;
  snippet: string;
  isRead: boolean;
  isStarred: boolean;
  hasAttachments: boolean;
  bodyState: number;
  /** True when the message has a List-Unsubscribe header (mailing list). */
  canUnsubscribe: boolean;
}

export interface ThreadDetail {
  id: number;
  subject: string;
  messages: MessageMeta[];
}

export interface AttachmentMeta {
  id: number;
  messageId: number;
  filename: string | null;
  mimeType: string | null;
  size: number;
  isInline: boolean;
}

export interface InviteView {
  method: "request" | "cancel" | "reply";
  uid: string;
  sequence: number;
  summary: string | null;
  location: string | null;
  organizerName: string | null;
  organizerEmail: string | null;
  startsAt: number | null; // unix seconds, null for all-day
  endsAt: number | null;
  isAllDay: boolean;
  startDate: string | null; // "YYYY-MM-DD", inclusive range
  endDate: string | null;
  rrule: string | null;
  attendeeCount: number;
  myResponse: "accepted" | "declined" | "tentative" | null;
  replyAttendee: string | null;
  replyPartstat: string | null;
  canRsvp: boolean;
}

/** One fired phishing heuristic; `code` maps to a `security.*` i18n key. */
export interface SignalReason {
  code: string;
  param: string | null;
}

/** A suspicious link. `href` matches `getAttribute("href")` exactly. */
export interface LinkFlag {
  href: string;
  host: string;
  reasons: SignalReason[];
}

export interface SecuritySignals {
  sender: SignalReason[];
  links: LinkFlag[];
}

/** State of the translate bar; absent/null when there is nothing to offer. */
export interface TranslateState {
  /** `html` is the translation, not the original. */
  showing: boolean;
  /** Translated subject for the pane heading; only set while `showing`. */
  subject?: string | null;
  /** A translation is stored, so showing it costs nothing. */
  cached: boolean;
  /** Part of the message is still in its original language: it outran the
   *  request budget, or the reply skipped segments. */
  truncated: boolean;
}

export interface RenderedBody {
  messageId: number;
  html: string;
  blockedImages: number;
  fromAddr: string | null;
  attachments: AttachmentMeta[];
  invite: InviteView | null;
  /** Phishing heuristics; absent/null when nothing fired. */
  security?: SecuritySignals | null;
  translate?: TranslateState | null;
}

export interface SearchHit {
  messageId: number;
  threadId: number | null;
  folderId: number;
  /** Role of the message's folder — the row's icon. */
  folderRole: string | null;
  /** The sender, or the recipients for mail we sent. */
  who: string;
  subject: string;
  date: number;
  /** Second line: body around the match, or the message's opening line. */
  preview: string | null;
}

export interface Draft {
  id: number;
  accountId: string;
  replyToMessageId: number | null;
  mode: string;
  to: string;
  cc: string;
  bcc: string;
  subject: string;
  body: string;
  /** The local message id this draft mirrors, when opened from the Drafts
   *  folder; null for ordinary local-only drafts. */
  originMessageId: number | null;
}

/** A file staged on a draft. Metadata only — the bytes stay in the backend. */
export interface DraftAttachment {
  id: number;
  draftId: number;
  filename: string;
  mimeType: string;
  size: number;
}

export interface SkimError {
  code: string;
  message: string;
}

/** Theme is two independent axes: temperature × lightness. */
export type Temperature = "cold" | "warm";
export type Lightness = "light" | "dark";
/** Persisted theme value, e.g. "warm-light". */
export type Theme = `${Temperature}-${Lightness}`;

export type SyncState = "syncing" | "idle" | "error" | "offline";
