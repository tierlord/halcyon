// Mirrors the serde types of halcyon-core and the Tauri commands.

export interface MessageHeader {
  uid: number
  message_id: string | null
  in_reply_to: string | null
  references: string[]
  subject: string | null
  from_name: string | null
  from_addr: string | null
  reply_to: string | null
  to: string[]
  cc: string[]
  /** Unix timestamp in seconds. */
  date: number | null
  size: number | null
  flags: string[]
  list_id: string | null
  list_unsubscribe: string[]
  list_unsubscribe_post: boolean
  dmarc_pass: boolean
}

export type PhishingLevel = 'none' | 'suspicious' | 'phishing'

/** Verdict of the phishing check (mirrors halcyon_core::phishing::PhishingInfo). */
export interface PhishingInfo {
  level: PhishingLevel
  /** Short German reasons, strongest first; empty when the level is "none". */
  reasons: { code: string; text: string }[]
  /** The user said "Ich kenne den Absender" (kept locally). */
  acknowledged: boolean
}

export interface MessageSummary {
  id: number
  account_id: number
  account_email: string
  folder_id: number
  folder_path: string
  folder_name: string
  folder_role: FolderRole | null
  preview: string | null
  has_attachments: boolean
  has_body: boolean
  phishing: PhishingInfo
  header: MessageHeader
}

export interface FolderInfo {
  id: number
  path: string
  name: string
  depth: number
  role: FolderRole | null
  selectable: boolean
  unread: number
  total: number
}

export interface AccountInfo {
  id: number
  email: string
  display_name: string | null
  unread_inbox: number
  folders: FolderInfo[]
}

export type Security = 'tls' | 'starttls' | 'plain'
export type AuthMethod = 'password' | 'oauth2'

export interface ServerConfig {
  host: string
  port: number
  security: Security
  username: string
  auth: AuthMethod
}

export interface Account {
  id: number
  email: string
  display_name: string | null
  imap: ServerConfig
  smtp: ServerConfig | null
}

export type DiscoverySource = 'provider' | 'ispdb' | 'mx-provider' | 'mx-ispdb' | 'srv' | 'guess'

export interface DiscoveryCandidate {
  source: DiscoverySource
  provider_name: string | null
  imap: ServerConfig
  smtp: ServerConfig | null
}

export interface DiscoverResult {
  candidates: DiscoveryCandidate[]
  reachable_index: number | null
  probe_error: string | null
}

export interface Overview {
  accounts: AccountInfo[]
  unread_inbox: number
}

export type FolderRole =
  | 'inbox'
  | 'sent'
  | 'drafts'
  | 'trash'
  | 'junk'
  | 'archive'
  | 'all'
  | 'flagged'

/** What the message list shows. */
export type View =
  | { kind: 'unified'; role: FolderRole }
  | { kind: 'account'; accountId: number; role: FolderRole }
  | {
      kind: 'folder'
      accountId: number
      folderId: number
      folderName: string
      folderRole: FolderRole | null
    }

export type SyncUpdate =
  | { kind: 'started' }
  | { kind: 'account'; email: string }
  | { kind: 'folder'; email: string; path: string; done: number; total: number }
  | { kind: 'bodies'; email: string; path: string; done: number; total: number }
  | { kind: 'failed'; email: string; error: string }
  | { kind: 'finished'; new_messages: number }

export interface Attachment {
  part: number
  name: string
  mime_type: string
  size: number
  inline: boolean
}

export interface MessageView {
  rendered: {
    document: string
    remote_blocked: number
    is_html: boolean
    dark: boolean
    /** Why there is no text to show although the message has some. */
    sealed?: 'encrypted' | 'signed' | null
  }
  attachments: Attachment[]
  otp_code?: string | null
}

export interface MaskedPreview {
  allowed: boolean
  confidential_reason: string | null
  masked_subject: string
  masked_body: string
  replacements: number
}

export type SourceMode = 'show' | 'bundle' | 'latest_only' | 'mute'

export type AnomalyKind =
  | 'dmarc_failed'
  | 'unusual_amount'
  | 'new_subject_pattern'
  | 'frequency_spike'
  | 'long_silence'

export interface SourceAnomaly {
  kind: AnomalyKind
  needs_you: boolean
  reason: string
}

export interface SourceRecord {
  id: number
  source_key: string
  display_name: string
  domain: string | null
  mode: SourceMode
  user_mode: boolean
  total_messages: number
  read_messages: number
  dmarc_pass_count: number
  is_newsletter: boolean
  first_seen_at: number
  last_seen_at: number
  median_interval_secs: number | null
  median_amount_cents: number | null
  amount_sample_count: number
  anomaly: SourceAnomaly | null
  patterns: string[]
  latest_message_id: number | null
}

export interface MessageTurnInfo {
  message_id: number
  status: 'needs_you' | 'waiting' | 'reading_along' | 'done'
  follow_up_due: boolean
  reason: string
  confidence: number
}

export interface BrandLogo {
  data_url: string
  bg: string | null
  padded: boolean
  scale: number
}

export type LiveState =
  | { state: 'push'; email: string }
  | { state: 'polling'; email: string }
  | { state: 'offline'; email: string; error: string }
  /** The server refuses the password; Halcyon stopped trying. */
  | { state: 'refused'; email: string; error: string }

export interface Recipient {
  name: string | null
  address: string
}

export type ReplyKind = 'reply' | 'reply_all' | 'forward'

/** What the composer edits and sends (mirrors halcyon_core::send::Draft). */
export interface Draft {
  account_id: number
  to: Recipient[]
  cc: Recipient[]
  bcc: Recipient[]
  subject: string
  body: string
  in_reply_to: string | null
  references: string[]
  reply_to_local_id: number | null
  attachments: DraftFile[]
}

/** A file attached to a draft; its content is in the store. */
export interface DraftFile {
  id: number
  name: string
  mime_type: string
  size: number
}

/** A saved draft (mirrors halcyon_core::drafts::StoredDraft). */
export interface StoredDraft {
  id: number
  draft: Draft
  updated_at: number
}

export type OutboxEvent =
  | { state: 'sending'; id: number; subject: string }
  | { state: 'sent'; id: number; subject: string }
  | { state: 'retrying'; id: number; subject: string; error: string; retry_in: number }
  | { state: 'failed'; id: number; subject: string; error: string }
  /** Sent, but the copy under "Gesendet" is not there yet; it is tried again. */
  | { state: 'sent_copy_delayed'; id: number; error: string }
  /** Delivered and filed. */
  | { state: 'filed'; id: number }

export interface OutboxEntry {
  id: number
  account_id: number
  subject: string
  recipients: string[]
  send_after: number
  /** `copy_due`/`copying`: delivered, only the copy under "Gesendet" is missing. */
  state: 'queued' | 'sending' | 'failed' | 'copy_due' | 'copying'
  attempts: number
  last_error: string | null
}

export interface BackupInfo {
  name: string
  created_at: number
  size: number
}

export const isSeen = (m: MessageSummary) => m.header.flags.includes('\\Seen')
export const isFlagged = (m: MessageSummary) => m.header.flags.includes('\\Flagged')
