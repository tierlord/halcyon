<script lang="ts">
  import { onMount, tick, untrack } from 'svelte'
  import * as api from './lib/api'
  import * as mock from './lib/mock'
  import AccountDialog from './lib/AccountDialog.svelte'
  import CaseBoard from './lib/CaseBoard.svelte'
  import {
    createMockSources,
    createMockTurns,
    type AsideCategory,
    type CaseItem,
    type CaseStatus,
  } from './lib/cases'
  import Composer from './lib/Composer.svelte'
  import ContextMenu, { type MenuItem } from './lib/ContextMenu.svelte'
  import type { SidebarTarget } from './lib/Sidebar.svelte'
  import Icon from './lib/Icon.svelte'
  import ShortcutsDialog from './lib/ShortcutsDialog.svelte'
  import { isCharacterKey, keyHint, shortcutsEnabled } from './lib/shortcuts.svelte'
  import Invoices from './lib/Invoices.svelte'
  import MessageList from './lib/MessageList.svelte'
  import ReadingPane from './lib/ReadingPane.svelte'
  import ClosePrompt from './lib/ClosePrompt.svelte'
  import OutboxDialog from './lib/OutboxDialog.svelte'
  import SafetyDialog from './lib/SafetyDialog.svelte'
  import Sidebar from './lib/Sidebar.svelte'
  import Today from './lib/Today.svelte'
  import { BundleStore } from './lib/bundleStore.svelte'
  import { FOR_YOU, bundleTarget } from './lib/bundles'
  import { buildToday, loadSince, saveSince, type Dismissal } from './lib/today'
  import { accountLabel } from './lib/format'
  import {
    type AccountInfo,
    isFlagged,
    isSeen,
    type Draft,
    type LiveState,
    type MessageTurnInfo,
    type OutboxEntry,
    type OutboxEvent,
    type ReplyKind,
    type MessageSummary,
    type Overview,
    type SourceMode,
    type SourceRecord,
    type SyncUpdate,
    type View,
  } from './lib/types'

  let overview: Overview | null = $state(null)
  let view: View = $state({ kind: 'unified', role: 'inbox' })
  /** Top-level view. "Heute" is where the app starts; `mail` is the classic mailbox. */
  let section: 'today' | 'invoices' | 'mail' = $state('today')
  /** The mail opened from "Heute" (shown in place of the Heute column). */
  let todayOpenId: number | null = $state(null)
  /** Expanded "Für dich" card; survives the round trip through the full reading view. */
  let todayExpanded: string | null = $state(null)
  let messages: MessageSummary[] = $state([])
  let loading = $state(true)
  /** First results of the three sources "Heute" draws its mail from (gates the placements call). */
  let messagesLoaded = $state(false)
  let casesLoaded = $state(false)
  let recentLoaded = $state(false)
  let selectedId: number | null = $state(null)
  let caseItems = $state<CaseItem[]>([])
  let asideCategories = $state<AsideCategory[]>([])
  let sourceItems = $state<SourceRecord[]>([])
  let turnMap = $state<Map<number, MessageTurnInfo>>(new Map())
  let selectedCaseId = $state<number | null>(null)
  let hoveredCaseId = $state<number | null>(null)
  /** The mail of all cases, wherever it is stored (not only the visible list). */
  let caseMessages = $state<MessageSummary[]>([])
  /** Inbox mail of the last days for "Heute", independent of the list's cap. */
  let recentMessages = $state<MessageSummary[]>([])
  /** Your own replies to the listed mail, from the Sent folders. */
  let replyMessages = $state<MessageSummary[]>([])
  let query = $state('')
  let searchInput: HTMLInputElement | undefined = $state()
  let syncing = $state(false)
  let syncStatus = $state('')
  let errors: string[] = $state([])
  let accountDialogOpen = $state(false)
  let shortcutsOpen = $state(false)
  let live: Record<string, LiveState> = $state({})
  // Accounts being synced right now: by the full sync (one at a time) or by
  // a background watcher.
  let fullSyncEmail: string | null = $state(null)
  let watcherActive: Record<string, boolean> = $state({})
  const busyEmails = $derived([
    ...(fullSyncEmail ? [fullSyncEmail] : []),
    ...Object.keys(watcherActive).filter((e) => watcherActive[e]),
  ])

  const DEFAULT_SIDEBAR_W = 240
  const MIN_SIDEBAR_W = 180
  const MAX_SIDEBAR_W = 420
  const DEFAULT_LIST_W = 380
  const MIN_LIST_W = 280
  const MIN_PANE_W = 360

  function loadWidth(key: string, fallback: number, min: number, max: number): number {
    try {
      const raw = localStorage.getItem(key)
      if (!raw) return fallback
      const n = Number(raw)
      if (Number.isFinite(n)) return Math.min(max, Math.max(min, Math.round(n)))
    } catch {
      // Ignore storage errors in restricted contexts.
    }
    return fallback
  }

  let sidebarWidth = $state(loadWidth('halcyon.sidebarWidth', DEFAULT_SIDEBAR_W, MIN_SIDEBAR_W, MAX_SIDEBAR_W))
  let listWidth = $state(loadWidth('halcyon.listWidth', DEFAULT_LIST_W, MIN_LIST_W, 900))
  let resizing = $state<'sidebar' | 'list' | null>(null)
  let dragStartX = 0
  let dragStartWidth = 0
  let appEl: HTMLDivElement | undefined = $state()
  let contentEl: HTMLDivElement | undefined = $state()

  function startResize(which: 'sidebar' | 'list', e: PointerEvent) {
    if (e.button !== 0) return
    e.preventDefault()
    resizing = which
    dragStartX = e.clientX
    dragStartWidth = which === 'sidebar' ? sidebarWidth : listWidth
    ;(e.currentTarget as HTMLElement).setPointerCapture(e.pointerId)
  }

  function onResizeMove(which: 'sidebar' | 'list', e: PointerEvent) {
    if (resizing !== which) return
    const delta = e.clientX - dragStartX
    if (which === 'sidebar') {
      const appW = appEl?.clientWidth ?? 1200
      const maxAllowed = Math.min(MAX_SIDEBAR_W, appW - MIN_LIST_W - MIN_PANE_W - 8)
      sidebarWidth = Math.round(Math.min(Math.max(MIN_SIDEBAR_W, maxAllowed), Math.max(MIN_SIDEBAR_W, dragStartWidth + delta)))
    } else {
      const contentW = contentEl?.clientWidth ?? 900
      const maxAllowed = Math.max(MIN_LIST_W, contentW - MIN_PANE_W - 4)
      listWidth = Math.round(Math.min(maxAllowed, Math.max(MIN_LIST_W, dragStartWidth + delta)))
    }
  }

  function stopResize(which: 'sidebar' | 'list') {
    if (resizing !== which) return
    resizing = null
    try {
      localStorage.setItem(
        which === 'sidebar' ? 'halcyon.sidebarWidth' : 'halcyon.listWidth',
        String(which === 'sidebar' ? sidebarWidth : listWidth),
      )
    } catch {
      // Ignore storage errors.
    }
  }

  /** Arrow keys move a column edge in steps; Home goes back to the default width. */
  function onResizeKey(which: 'sidebar' | 'list', e: KeyboardEvent) {
    const step = e.shiftKey ? 64 : 16
    const delta = e.key === 'ArrowLeft' ? -step : e.key === 'ArrowRight' ? step : 0
    if (e.key === 'Home') {
      e.preventDefault()
      resetWidth(which)
      return
    }
    if (!delta) return
    e.preventDefault()
    if (which === 'sidebar') {
      const appW = appEl?.clientWidth ?? 1200
      const maxAllowed = Math.max(MIN_SIDEBAR_W, Math.min(MAX_SIDEBAR_W, appW - MIN_LIST_W - MIN_PANE_W - 8))
      sidebarWidth = Math.min(maxAllowed, Math.max(MIN_SIDEBAR_W, sidebarWidth + delta))
    } else {
      const contentW = contentEl?.clientWidth ?? 900
      const maxAllowed = Math.max(MIN_LIST_W, contentW - MIN_PANE_W - 4)
      listWidth = Math.min(maxAllowed, Math.max(MIN_LIST_W, listWidth + delta))
    }
    resizing = which
    stopResize(which)
  }

  function resetWidth(which: 'sidebar' | 'list') {
    if (which === 'sidebar') {
      sidebarWidth = DEFAULT_SIDEBAR_W
    } else {
      listWidth = DEFAULT_LIST_W
    }
    try {
      localStorage.removeItem(which === 'sidebar' ? 'halcyon.sidebarWidth' : 'halcyon.listWidth')
    } catch {
      // Ignore storage errors.
    }
  }

  // The sidebar animation lingers briefly after an account goes idle. A sync
  // often ends and the next begins right away (watcher after full sync, or
  // folder by folder); without this the animation would restart mid-sweep.
  const LINGER_MS = 1200
  let activeEmails: string[] = $state([])
  const lingerTimers = new Map<string, ReturnType<typeof setTimeout>>()
  $effect(() => {
    const busy = busyEmails
    untrack(() => {
      for (const email of busy) {
        clearTimeout(lingerTimers.get(email))
        lingerTimers.delete(email)
        if (!activeEmails.includes(email)) activeEmails = [...activeEmails, email]
      }
      for (const email of activeEmails) {
        if (busy.includes(email) || lingerTimers.has(email)) continue
        lingerTimers.set(
          email,
          setTimeout(() => {
            lingerTimers.delete(email)
            activeEmails = activeEmails.filter((e) => e !== email)
          }, LINGER_MS),
        )
      }
    })
  })
  const liveStates = $derived(Object.values(live))
  const liveOffline = $derived(liveStates.filter((s) => s.state === 'offline'))
  const liveRefused = $derived(liveStates.filter((s) => s.state === 'refused'))

  const messagePool = $derived.by(() => {
    if (api.isMock) {
      void mockRev
      return mock.allMockMessages()
    }
    const byId = new Map(messages.map((m) => [m.id, m]))
    for (const m of [...caseMessages, ...replyMessages, ...recentMessages]) if (!byId.has(m.id)) byId.set(m.id, m)
    return [...byId.values()]
  })
  const selected = $derived(messagePool.find((m) => m.id === selectedId) ?? null)
  const activeCase = $derived(caseItems.find((c) => c.id === selectedCaseId) ?? null)
  const hoveredCase = $derived(caseItems.find((c) => c.id === hoveredCaseId) ?? null)
  const highlightedIds = $derived(hoveredCase ? hoveredCase.messageIds : [])
  const sentReplies = $derived.by(() => {
    const map = new Map<string, MessageSummary[]>()
    for (const m of messagePool) {
      if (m.folder_role !== 'sent' || !m.header.in_reply_to) continue
      const list = map.get(m.header.in_reply_to) ?? []
      list.push(m)
      map.set(m.header.in_reply_to, list)
    }
    return map
  })
  const displayedMessages = $derived.by(() => {
    if (!activeCase) return hiddenMails.size > 0 ? messages.filter((m) => !hiddenMails.has(m.id)) : messages
    const set = new Set(activeCase.messageIds)
    return messagePool
      .filter((m) => set.has(m.id) && !hiddenMails.has(m.id))
      .sort((a, b) => (a.header.date ?? 0) - (b.header.date ?? 0))
  })
  const searching = $derived(query.trim().length > 0)
  const title = $derived.by(() => {
    if (activeCase) return activeCase.title
    if (searching) return `Suche: ${query.trim()}`
    const v = view
    if (v.kind === 'unified') return 'Alle Posteingänge'
    const acc = overview?.accounts.find((a) => a.id === v.accountId)
    const label = acc ? accountLabel(acc.email) : null
    if (v.kind === 'folder') {
      return label ? `${v.folderName} · ${label}` : v.folderName
    }
    return label ? `Posteingang · ${label}` : 'Posteingang'
  })

  // Requests can overlap while typing; only the newest result is shown.
  let requestSeq = 0
  async function load() {
    const seq = ++requestSeq
    loading = true
    try {
      const result = searching ? await api.search(query.trim()) : await api.messages(view)
      if (seq !== requestSeq) return
      messages = result
      const kept = [...result, ...replyMessages, ...caseMessages]
      if (!kept.some((m) => m.id === selectedId)) selectedId = null
      loadReplies(result, seq)
    } catch (e) {
      errors = [...errors, String(e)]
    } finally {
      if (seq === requestSeq) loading = false
      messagesLoaded = true
      if (!searching || !recentLoaded) void loadRecent()
    }
  }

  /** Bundles list 14 days of mail; the last visit may reach further back. */
  const BUNDLE_WINDOW_S = 14 * 86_400
  let recentSeq = 0
  async function loadRecent() {
    if (api.isMock) return
    const seq = ++recentSeq
    const since = Math.min(todaySince, Math.floor(Date.now() / 1000) - BUNDLE_WINDOW_S)
    try {
      const list = await api.inboxSince(since)
      if (seq === recentSeq) {
        recentMessages = list
        recentLoaded = true
      }
    } catch (e) {
      console.warn('Mails der letzten Tage nicht geladen', e)
      recentLoaded = true
    }
  }

  async function loadReplies(list: MessageSummary[], seq: number) {
    const ids = list
      .filter((m) => m.folder_role !== 'sent')
      .map((m) => m.header.message_id)
      .filter((id): id is string => !!id)
    try {
      const [replies, turns] = await Promise.all([
        ids.length > 0 ? api.sentReplies(ids) : Promise.resolve([]),
        list.length > 0
          ? api.threadTurns(list.slice(0, 200).map((m) => m.id))
          : Promise.resolve([]),
      ])
      if (seq === requestSeq) {
        replyMessages = replies
        const all = api.isMock
          ? createMockTurns(mock.allMockMessages()).map(api.applyMockTurnDismissal)
          : turns
        turnMap = new Map(all.map((t) => [t.message_id, t]))
      }
    } catch (e) {
      console.warn('Eigene Antworten nicht geladen', e)
    }
  }

  async function refreshOverview() {
    try {
      overview = await api.overview()
    } catch (e) {
      errors = [...errors, String(e)]
    }
  }

  let searchTimer: ReturnType<typeof setTimeout> | undefined
  function onSearchInput() {
    if (searching && section !== 'mail') showSection('mail')
    clearTimeout(searchTimer)
    searchTimer = setTimeout(load, 150)
  }

  /** Since when "Heute" summarises; read again whenever it opens. */
  let todaySince = $state(loadSince(api.isMock ? 72 * 3600 : 24 * 3600))

  function showSection(next: 'today' | 'invoices' | 'mail') {
    if (section === 'today' && next !== 'today') saveSince()
    if (next === 'today' && section !== 'today') {
      todaySince = loadSince(api.isMock ? 72 * 3600 : 24 * 3600)
      // Heute summarises the unified inbox; make sure that is what is loaded.
      if (view.kind !== 'unified' || searching) {
        view = { kind: 'unified', role: 'inbox' }
        query = ''
        load()
      }
    }
    todayOpenId = null
    todayExpanded = null
    casesEntry = false
    section = next
  }

  // "Vorgänge & Quellen" opens the unified inbox too; remember which entry
  // led there so the sidebar marks only that one.
  let casesEntry = $state(false)

  function selectView(v: View) {
    casesEntry = false
    showSection('mail')
    view = v
    query = ''
    selectedId = null
    load()
  }

  let statusTimer: ReturnType<typeof setTimeout> | undefined
  function flashStatus(text: string, after: string) {
    clearTimeout(statusTimer)
    syncStatus = text
    statusTimer = setTimeout(() => (syncStatus = after), 8000)
  }

  function handleSync(u: SyncUpdate) {
    switch (u.kind) {
      case 'started':
        clearTimeout(statusTimer)
        syncing = true
        syncStatus = 'Synchronisiere …'
        errors = []
        break
      case 'account':
        syncStatus = accountLabel(u.email)
        fullSyncEmail = u.email
        break
      case 'folder':
        syncStatus = `${accountLabel(u.email)} · ${u.path} ${u.done}/${u.total}`
        break
      case 'bodies':
        syncStatus = `${accountLabel(u.email)} · lade Inhalte ${u.done}/${u.total}`
        break
      case 'failed':
        errors = [...errors, `${u.email ? accountLabel(u.email) + ': ' : ''}${u.error}`]
        break
      case 'finished': {
        syncing = false
        fullSyncEmail = null
        const time = new Date().toLocaleTimeString('de-DE', { hour: '2-digit', minute: '2-digit' })
        // The result of this run is shown briefly; afterwards only when it
        // ran, so the toolbar never shows a stale count.
        flashStatus(
          u.new_messages === 0
            ? 'Abgerufen – alles aktuell'
            : `Abgerufen – ${u.new_messages} neue Nachricht${u.new_messages === 1 ? '' : 'en'}`,
          `Zuletzt abgerufen um ${time}`,
        )
        refreshOverview()
        load()
        break
      }
    }
  }

  // ----- actions on messages ---------------------------------------------

  /** Applies a flag change locally at once; the backend syncs it later. */
  async function setFlag(ids: number[], flag: 'seen' | 'flagged', on: boolean) {
    const name = flag === 'seen' ? '\\Seen' : '\\Flagged'
    const wanted = new Set(ids)
    // The mail of a case is not in the list, but shown and flagged like it.
    for (const list of [messages, caseMessages, replyMessages, recentMessages]) {
      for (const m of list) {
        if (!wanted.has(m.id)) continue
        const flags = m.header.flags.filter((f) => f !== name)
        if (on) flags.push(name)
        m.header.flags = flags
      }
    }
    try {
      await api.setFlag(ids, flag, on)
      if (api.isMock) mockRev += 1
      if (flag === 'seen') refreshOverview()
    } catch (e) {
      errors = [...errors, String(e)]
      load()
    }
  }

  function toggleRead(m: MessageSummary) {
    setFlag([m.id], 'seen', !isSeen(m))
  }

  function toggleFlag(m: MessageSummary) {
    setFlag([m.id], 'flagged', !isFlagged(m))
  }

  /** Mails in the trash about to go for good, with any others picked along. */
  let confirmDelete: MessageSummary[] | null = $state(null)

  async function deleteMessage(m: MessageSummary, confirmed = false) {
    // Messages in the trash are deleted for good: ask first.
    if (m.folder_role === 'trash' && !confirmed) {
      confirmDelete = [m]
      return
    }
    confirmDelete = null
    const index = messages.findIndex((x) => x.id === m.id)
    try {
      await api.deleteMessages([m.id])
      messages = messages.filter((x) => x.id !== m.id)
      if (selectedId === m.id) {
        selectedId = messages[Math.min(index, messages.length - 1)]?.id ?? null
      }
      refreshOverview()
    } catch (e) {
      errors = [...errors, String(e)]
    }
  }

  // ----- several mails at once ---------------------------------------------

  let messageList: ReturnType<typeof MessageList> | undefined = $state()
  let picked = $state.raw<Set<number>>(new Set())
  /** Only what is still listed: a sync may have taken a picked mail away. */
  const pickedMails = $derived(picked.size > 0 ? displayedMessages.filter((m) => picked.has(m.id)) : [])

  // Another list, another selection: nothing out of sight may stay picked.
  const listKey = $derived(JSON.stringify([section, view, query.trim(), selectedCaseId]))
  $effect(() => {
    void listKey
    picked = new Set()
  })

  function setFlagOn(mails: MessageSummary[], flag: 'seen' | 'flagged', on: boolean) {
    const has = flag === 'seen' ? isSeen : isFlagged
    const ids = mails.filter((m) => has(m) !== on).map((m) => m.id)
    if (ids.length > 0) void setFlag(ids, flag, on)
  }

  function mailCount(n: number): string {
    return n === 1 ? '1 Mail' : `${n} Mails`
  }

  function deletePicked(mails: MessageSummary[]) {
    // The trash is the end of the line: no "Rückgängig", so ask first.
    if (mails.some((m) => m.folder_role === 'trash')) {
      confirmDelete = mails
      return
    }
    removeLater(mails.map((m) => m.id), `${mailCount(mails.length)} gelöscht`, api.deleteMessages)
  }

  async function deleteConfirmed(mails: MessageSummary[]) {
    if (mails.length === 1) return deleteMessage(mails[0], true)
    confirmDelete = null
    const ids = mails.map((m) => m.id)
    setHiddenMails(ids, true)
    await removeNow(ids, api.deleteMessages)
  }

  function junkPicked(mails: MessageSummary[]) {
    removeLater(
      mails.map((m) => m.id),
      `${mailCount(mails.length)} in den Spam-Ordner verschoben`,
      api.moveToJunk,
    )
  }

  /** Bumped after a change in the browser preview, whose sample data is not reactive. */
  let mockRev = $state(0)

  function hasJunkFolder(m: MessageSummary | null): boolean {
    if (!m || m.folder_role === 'junk') return false
    const account = (overview as Overview | null)?.accounts.find((a) => a.id === m.account_id)
    return !!account?.folders.some((f) => f.role === 'junk')
  }

  /** The banner's "In den Spam-Ordner": the user asked for it, nothing moves on its own. */
  async function junkMessage(m: MessageSummary) {
    const index = messages.findIndex((x) => x.id === m.id)
    try {
      await api.moveToJunk([m.id])
      messages = messages.filter((x) => x.id !== m.id)
      caseMessages = caseMessages.filter((x) => x.id !== m.id)
      recentMessages = recentMessages.filter((x) => x.id !== m.id)
      if (selectedId === m.id) {
        selectedId = messages[Math.min(index, messages.length - 1)]?.id ?? null
      }
      if (todayOpenId === m.id) todayOpenId = null
      mockRev += 1
      refreshOverview()
      showToast({ kind: 'done', text: 'In den Spam-Ordner verschoben.' }, 3000)
    } catch (e) {
      errors = [...errors, String(e)]
    }
  }

  /** "Ich kenne den Absender": kept locally, collapses the banner. */
  async function acknowledgePhishing(m: MessageSummary, on: boolean) {
    try {
      await api.acknowledgePhishing(m.id, on)
      for (const list of [messages, caseMessages, replyMessages, recentMessages]) {
        for (const x of list) {
          if (x.id === m.id) x.phishing = { ...x.phishing, acknowledged: on }
        }
      }
      mockRev += 1
    } catch (e) {
      errors = [...errors, String(e)]
    }
  }

  // ----- sidebar context menu ------------------------------------------------

  let menu: { x: number; y: number; items: MenuItem[] } | null = $state(null)
  let confirmEmpty: { folderId: number; name: string; account: string; total: number } | null =
    $state(null)

  async function markRead(folderIds: number[]) {
    try {
      await api.markFoldersRead(folderIds)
      refreshOverview()
      load()
    } catch (e) {
      errors = [...errors, String(e)]
    }
  }

  async function emptyNow(folderId: number) {
    confirmEmpty = null
    try {
      const n = await api.emptyFolder(folderId)
      showToast({ kind: 'done', text: `${n} Nachricht${n === 1 ? '' : 'en'} endgültig gelöscht.` }, 3000)
      refreshOverview()
      load()
    } catch (e) {
      errors = [...errors, String(e)]
    }
  }

  function openContext(target: SidebarTarget, x: number, y: number) {
    const inboxes = (accs: AccountInfo[]) =>
      accs.flatMap((a) => a.folders.filter((f) => f.role === 'inbox' && f.unread > 0).map((f) => f.id))
    const sync: MenuItem = { label: 'Jetzt abrufen', icon: 'sync', action: () => api.startSync() }
    let items: MenuItem[]
    if (target.kind === 'unified') {
      const ids = inboxes(overview?.accounts ?? [])
      items = [
        { label: 'Alle als gelesen markieren', icon: 'mailopen', disabled: !ids.length, action: () => markRead(ids) },
        sync,
      ]
    } else if (target.kind === 'account') {
      const ids = inboxes([target.account])
      items = [
        { label: 'Posteingang als gelesen markieren', icon: 'mailopen', disabled: !ids.length, action: () => markRead(ids) },
        sync,
        { label: 'Konto bearbeiten …', icon: 'pencil', action: () => (accountDialogOpen = true) },
      ]
    } else {
      const f = target.folder
      items = [
        { label: 'Alle als gelesen markieren', icon: 'mailopen', disabled: f.unread === 0, action: () => markRead([f.id]) },
      ]
      if (f.role === 'junk' || f.role === 'trash') {
        items.push({
          label: f.role === 'junk' ? 'Spam leeren …' : 'Papierkorb leeren …',
          icon: 'trash',
          danger: true,
          disabled: f.total === 0,
          action: () =>
            (confirmEmpty = { folderId: f.id, name: f.name, account: accountLabel(target.account.email), total: f.total }),
        })
      }
    }
    menu = { x, y, items }
  }

  // ----- writing -----------------------------------------------------------

  /**
   * The open editor. `session` tells one editor from the next: a replaced
   * editor reports its kept text late, and that must not land in the new one.
   */
  type Composing = { session: number; draft: Draft; draftId: number | null | Promise<number | null>; unsaved: boolean }
  let composing: Composing | null = $state(null)
  // Bumped to build the editor anew (a new message, or new text for it).
  let composerKey = $state(0)
  let composerSession = 0
  /** The last text an editor left behind; closing waits until it is saved. */
  let keeping: Promise<unknown> = Promise.resolve()

  /** `unsaved`: the text exists nowhere else, so closing the editor must keep it. */
  function openComposer(d: Draft, draftId: number | null = null, unsaved = false) {
    composing = { session: ++composerSession, draft: d, draftId, unsaved }
    composerKey++
  }

  /**
   * An editor went away and kept its text as a draft. Still the open one
   * (it moved to the other view): it starts again with that text. Closed or
   * replaced: a short note says where the text is.
   */
  function keptDraft(session: number, d: Draft, draftId: Promise<number | null>) {
    keeping = draftId
    // Reported while the editor is torn down, where Svelte still shows the
    // state from before the change; look once the change is through.
    queueMicrotask(() => {
      if (composing?.session === session) {
        composing = { session, draft: d, draftId, unsaved: false }
        composerKey++
      } else {
        showToast({ kind: 'kept', draft: d, draftId }, 6000)
      }
    })
  }

  async function editDraft(m: MessageSummary) {
    try {
      const stored = await api.editServerDraft(m.id)
      openComposer(stored.draft, stored.id)
    } catch (e) {
      errors = [...errors, String(e)]
    }
  }

  function newMessage() {
    const accountId =
      view.kind === 'account' || view.kind === 'folder'
        ? view.accountId
        : (overview?.accounts[0]?.id ?? 0)
    openComposer({
      account_id: accountId,
      to: [],
      cc: [],
      bcc: [],
      subject: '',
      body: '',
      in_reply_to: null,
      references: [],
      reply_to_local_id: null,
      attachments: [],
    })
  }

  async function reply(m: MessageSummary, kind: ReplyKind) {
    try {
      const seed = await api.composeReply(m.id, kind)
      openComposer({
        account_id: seed.account_id,
        to: seed.draft.to,
        cc: seed.draft.cc,
        bcc: [],
        subject: seed.draft.subject,
        body: seed.draft.body,
        in_reply_to: seed.draft.in_reply_to,
        references: seed.draft.references,
        reply_to_local_id: kind === 'forward' ? null : m.id,
        attachments: seed.attachments,
      })
    } catch (e) {
      errors = [...errors, String(e)]
    }
  }

  // The toast at the bottom: undo window, sending, result.
  type Toast =
    | { kind: 'undo'; id: number; until: number; subject: string }
    | { kind: 'busy' | 'done' | 'info'; text: string }
    | { kind: 'failed'; id: number; text: string }
    | { kind: 'kept'; draft: Draft; draftId: Promise<number | null> }
  let toast: Toast | null = $state(null)
  let now = $state(Date.now())
  let toastTimer: ReturnType<typeof setTimeout> | undefined
  $effect(() => {
    if (toast?.kind !== 'undo') return
    const tick = setInterval(() => (now = Date.now()), 250)
    return () => clearInterval(tick)
  })
  function showToast(t: Toast, hideAfterMs?: number) {
    clearTimeout(toastTimer)
    // The countdown reads `now`; start it from the current time.
    now = Date.now()
    toast = t
    if (hideAfterMs) toastTimer = setTimeout(() => (toast = null), hideAfterMs)
  }

  async function send(d: Draft, draftId: number | null) {
    const ticket = await api.sendMessage(d, draftId)
    composing = null
    void refreshOutbox()
    showToast({ kind: 'undo', id: ticket.id, until: ticket.send_after * 1000, subject: d.subject })
  }

  async function undoSend(id: number) {
    if (await editOutgoing(id)) {
      showToast({ kind: 'info', text: 'Senden abgebrochen.' }, 3000)
    } else {
      showToast({ kind: 'info', text: 'Zu spät – die Nachricht ist schon unterwegs.' }, 4000)
    }
  }

  /** Back to the editor; false if the mail is already on its way. */
  async function editOutgoing(id: number): Promise<boolean> {
    try {
      const stored = await api.takeBack(id)
      if (stored) openComposer(stored.draft, stored.id, true)
      return stored !== null
    } catch (e) {
      errors = [...errors, String(e)]
      return false
    } finally {
      void refreshOutbox()
    }
  }

  async function editFailed(id: number) {
    toast = null
    await editOutgoing(id)
  }

  // Everything that has not left yet stays visible here, also after a restart.
  let outbox: OutboxEntry[] = $state([])
  let outboxOpen = $state(false)
  let safetyOpen = $state(false)
  // In the "undo" window the toast shows the mail already.
  const outboxShown = $derived(outbox.filter((o) => o.state === 'failed' || o.attempts > 0))
  async function refreshOutbox() {
    try {
      outbox = await api.outboxList()
    } catch (e) {
      errors = [...errors, String(e)]
    }
  }

  // Closing: save the open editor, let waiting mail leave, then go.
  let closing = $state(false)
  /** Still under way; a mail that already failed once needs no more waiting. */
  const leaving = $derived(
    outbox.filter((o) => o.state === 'sending' || o.state === 'copying' || (o.state === 'queued' && o.attempts === 0) || (o.state === 'copy_due' && o.attempts === 0)),
  )
  /** Mail that did not make it while the user was closing. */
  let stuckBefore = new Set<number>()
  const stuck = $derived(
    closing ? outbox.filter((o) => !leaving.includes(o) && !stuckBefore.has(o.id) && o.state !== 'copy_due') : [],
  )

  async function startClosing() {
    composing = null
    // The editor reports its text while it is torn down.
    await tick()
    try {
      // Taken over first: Halcyon must not close under a slow save.
      await refreshOutbox()
      stuckBefore = new Set(outbox.filter((o) => o.attempts > 0 && o.state !== 'sending').map((o) => o.id))
      await api.prepareClose()
      if (section === 'today') saveSince()
      await flushUndo()
      await keeping
      closing = true
      await refreshOutbox()
      await closeWhenDone()
    } catch (e) {
      errors = [...errors, String(e)]
      await stayOpen()
    }
  }

  async function closeWhenDone() {
    if (closing && leaving.length === 0 && stuck.length === 0) await api.closeApp()
  }

  async function stayOpen() {
    closing = false
    await api.cancelClose()
  }

  function handleOutbox(e: OutboxEvent) {
    void refreshOutbox().then(closeWhenDone)
    switch (e.state) {
      case 'sending':
        showToast({ kind: 'busy', text: 'Wird gesendet …' })
        break
      case 'sent':
        showToast({ kind: 'done', text: 'Gesendet.' }, 3000)
        break
      case 'retrying':
        showToast(
          { kind: 'info', text: `Senden fehlgeschlagen (${e.error}). Neuer Versuch in ${e.retry_in} s.` },
          8000,
        )
        break
      case 'failed':
        showToast({ kind: 'failed', id: e.id, text: `„${e.subject}" wurde nicht gesendet: ${e.error}` })
        break
      // The outbox entry in the sidebar shows it until the copy is there.
      case 'sent_copy_delayed':
      case 'filed':
        break
    }
  }

  // Opening a message marks it read – once per opening, so "mark unread"
  // on the open message sticks.
  let autoMarkedId: number | null = null
  $effect(() => {
    const id = selectedId
    untrack(() => {
      if (id === null || id === autoMarkedId) return
      autoMarkedId = id
      const m = messages.find((x) => x.id === id)
      if (m && !isSeen(m)) setFlag([m.id], 'seen', true)
    })
  })

  function moveSelection(delta: number) {
    const list = messages.filter((m) => !hiddenMails.has(m.id))
    if (list.length === 0) return
    const index = list.findIndex((m) => m.id === selectedId)
    const next = index < 0 ? 0 : Math.min(list.length - 1, Math.max(0, index + delta))
    selectedId = list[next].id
  }

  // Development-only animation test bench (design/interaktion.md):
  // Ctrl+Shift+B or the address hash #bewegungstest.
  // Loaded on demand inside DEV-only branches, so release builds drop it.
  let MotionLab = $state<typeof import('./lib/MotionLab.svelte').default | null>(null)
  let motionLab = $state(false)

  function toggleMotionLab(on: boolean) {
    if (!import.meta.env.DEV) return
    motionLab = on
    if (on && !MotionLab) {
      void import('./lib/MotionLab.svelte').then((m) => (MotionLab = m.default))
    }
  }
  if (import.meta.env.DEV && location.hash === '#bewegungstest') toggleMotionLab(true)

  function onKeydown(e: KeyboardEvent) {
    if (import.meta.env.DEV && e.ctrlKey && e.shiftKey && e.key.toLowerCase() === 'b') {
      e.preventDefault()
      toggleMotionLab(!motionLab)
      return
    }
    if (motionLab) return
    if (outboxOpen || safetyOpen || closing) return
    if (accountDialogOpen || composing || menu || confirmEmpty || shortcutsOpen) return
    if (confirmDelete) {
      if (e.key === 'Escape') confirmDelete = null
      return
    }
    const typing =
      e.target instanceof HTMLInputElement ||
      e.target instanceof HTMLTextAreaElement ||
      e.target instanceof HTMLSelectElement
    if (e.key === 'Escape' && typing) {
      query = ''
      searchInput?.blur()
      load()
      return
    }
    if (typing || e.ctrlKey || e.metaKey || e.altKey) {
      // Strg+K stays on with single-key shortcuts off: it cannot fire by accident.
      if ((e.ctrlKey || e.metaKey) && e.key === 'k') {
        e.preventDefault()
        searchInput?.focus()
      } else if (!typing && section === 'mail' && (e.ctrlKey || e.metaKey) && e.key === 'a') {
        e.preventDefault()
        messageList?.pickAll()
      }
      return
    }
    if (section === 'mail' && e.shiftKey && (e.key === 'ArrowDown' || e.key === 'ArrowUp')) {
      e.preventDefault()
      messageList?.extendPick(e.key === 'ArrowDown' ? 1 : -1)
      return
    }
    if (e.key === 'Escape' && pickedMails.length > 0) {
      e.preventDefault()
      picked = new Set()
      return
    }
    // Single character keys can fire by accident (speech input, a slipped
    // finger); with the switch off they do nothing (WCAG 2.1.4).
    if (!shortcutsEnabled() && isCharacterKey(e.key)) return
    if (e.key === '?') {
      e.preventDefault()
      shortcutsOpen = true
    } else if (e.key === '/') {
      e.preventDefault()
      searchInput?.focus()
    } else if (e.key === 'ArrowDown' || e.key === 'j') {
      e.preventDefault()
      moveSelection(1)
    } else if (e.key === 'ArrowUp' || e.key === 'k') {
      e.preventDefault()
      moveSelection(-1)
    } else if (e.key === 'c') {
      e.preventDefault()
      newMessage()
    } else if (section === 'mail' && selected && e.key === 'x') {
      messageList?.togglePick(selected.id)
    } else if (pickedMails.length > 0 && e.key === 'u') {
      setFlagOn(pickedMails, 'seen', pickedMails.some((m) => !isSeen(m)))
    } else if (pickedMails.length > 0 && e.key === 's') {
      setFlagOn(pickedMails, 'flagged', !pickedMails.every(isFlagged))
    } else if (pickedMails.length > 0 && (e.key === 'Delete' || e.key === '#')) {
      e.preventDefault()
      deletePicked(pickedMails)
    } else if (selected && e.key === 'r') {
      e.preventDefault()
      reply(selected, 'reply')
    } else if (selected && e.key === 'a') {
      e.preventDefault()
      reply(selected, 'reply_all')
    } else if (selected && e.key === 'f') {
      e.preventDefault()
      reply(selected, 'forward')
    } else if (selected && e.key === 'u') {
      toggleRead(selected)
    } else if (selected && e.key === 's') {
      toggleFlag(selected)
    } else if (selected && (e.key === 'Delete' || e.key === '#')) {
      e.preventDefault()
      deleteMessage(selected)
    }
  }

  async function loadCases() {
    try {
      const [r, srcs] = await Promise.all([api.cases(), api.sources()])
      caseItems = r.cases
      asideCategories = r.categories
      sourceItems = api.isMock ? createMockSources(mock.allMockMessages()) : srcs
      const srcMsgIds = srcs
        .map((s) => s.latest_message_id)
        .filter((id): id is number => id != null)
      const ids = [...new Set([...r.cases.flatMap((c) => c.messageIds), ...srcMsgIds])]
      caseMessages = ids.length > 0 ? await api.messagesByIds(ids) : []
      if (selectedCaseId != null && !caseItems.some((c) => c.id === selectedCaseId)) {
        selectedCaseId = null
      }
    } catch (e) {
      console.warn('Vorgänge konnten nicht geladen werden', e)
    } finally {
      casesLoaded = true
    }
  }

  async function changeSourceMode(sourceId: number, mode: SourceMode) {
    const before = sourceItems
    sourceItems = sourceItems.map((s) => (s.id === sourceId ? { ...s, mode, user_mode: true } : s))
    try {
      await api.setSourceMode(sourceId, mode)
    } catch (e) {
      sourceItems = before
      console.warn('Quellen-Modus nicht gespeichert', e)
    }
  }

  async function dismissAnomaly(sourceId: number) {
    const before = sourceItems
    sourceItems = sourceItems.map((s) => (s.id === sourceId ? { ...s, anomaly: null } : s))
    try {
      await api.dismissSourceAnomaly(sourceId)
    } catch (e) {
      sourceItems = before
      console.warn('Anomalie konnte nicht ausgeblendet werden', e)
    }
  }

  async function handleRemoveSource(sourceId: number, asJunk: boolean) {
    sourceItems = sourceItems.filter((s) => s.id !== sourceId)
    try {
      await api.removeSource(sourceId, asJunk)
      await Promise.all([loadCases(), load(), refreshOverview()])
    } catch (e) {
      errors = [...errors, String(e)]
      await loadCases()
    }
  }

  async function changeCaseStatus(caseId: number, status: CaseStatus) {
    const before = caseItems
    caseItems =
      status === 'rejected'
        ? caseItems.filter((c) => c.id !== caseId)
        : caseItems.map((c) => (c.id === caseId ? { ...c, status } : c))
    if (status !== 'needs_you' && status !== 'waiting') selectedCaseId = null
    try {
      await api.setCaseStatus(caseId, status)
    } catch (e) {
      caseItems = before
      console.warn('Status nicht gespeichert', e)
    }
  }

  // ----- Heute -----------------------------------------------------------

  /** How long the "Rückgängig" bar stays; a deferred dismissal is committed after it. */
  const UNDO_MS = 6000
  interface PendingUndo {
    label: string
    undo: () => void
    /** Deferred part, run when the window expires (or another item is removed). */
    commit?: () => void | Promise<void>
  }
  let pendingUndo = $state<PendingUndo | null>(null)
  let pendingTimer: ReturnType<typeof setTimeout> | undefined
  /** Anomalies hidden during the undo window; there is no way to restore one afterwards. */
  let hiddenAnomalies = $state<Set<number>>(new Set())

  /** Resolves when the deferred action is through. */
  function flushUndo(): Promise<void> {
    clearTimeout(pendingTimer)
    const p = pendingUndo
    pendingUndo = null
    return Promise.resolve(p?.commit?.())
  }

  function offerUndo(p: PendingUndo) {
    flushUndo()
    pendingUndo = p
    pendingTimer = setTimeout(() => void flushUndo(), UNDO_MS)
  }

  function undoLast() {
    clearTimeout(pendingTimer)
    const p = pendingUndo
    pendingUndo = null
    p?.undo()
  }

  /**
   * Mail deleted or moved to spam: hidden at once, moved when the undo
   * window ends (or the next undoable action starts). The core cannot bring a
   * deleted mail back, so the deletion itself waits.
   */
  let hiddenMails = $state<Set<number>>(new Set())

  function setHiddenMails(ids: number[], hide: boolean) {
    const next = new Set(hiddenMails)
    for (const id of ids) {
      if (hide) next.add(id)
      else next.delete(id)
    }
    hiddenMails = next
  }

  function removeLater(ids: number[], label: string, remove: (ids: number[]) => Promise<number>) {
    if (ids.length === 0) return
    setHiddenMails(ids, true)
    picked = new Set()
    // Closed rather than moved on: the next mail would count as read.
    if (selectedId != null && ids.includes(selectedId)) selectedId = null
    offerUndo({
      label,
      undo: () => setHiddenMails(ids, false),
      commit: () => removeNow(ids, remove),
    })
  }

  /** Removes mails that are hidden already; shows them again if that fails. */
  async function removeNow(ids: number[], remove: (ids: number[]) => Promise<number>) {
    try {
      await remove(ids)
      const gone = new Set(ids)
      const stays = (m: MessageSummary) => !gone.has(m.id)
      messages = messages.filter(stays)
      caseMessages = caseMessages.filter(stays)
      replyMessages = replyMessages.filter(stays)
      recentMessages = recentMessages.filter(stays)
      if (selectedId != null && gone.has(selectedId)) selectedId = null
      if (api.isMock) mockRev += 1
      // A list requested before the removal may still hold the mail; ask anew.
      void load()
      refreshOverview()
    } catch (e) {
      errors = [...errors, String(e)]
    } finally {
      // Never left hidden: the database gives a freed id to the next new mail.
      setHiddenMails(ids, false)
    }
  }

  function deleteFromToday(ids: number[], label: string) {
    removeLater(ids, label, api.deleteMessages)
  }

  function setTurnStatus(messageId: number, info: MessageTurnInfo | undefined) {
    const next = new Map(turnMap)
    if (info) next.set(messageId, info)
    else next.delete(messageId)
    turnMap = next
  }

  function dismissFromToday(d: Dismissal, label = 'Ausgeblendet') {
    if (d.kind === 'case') {
      void changeCaseStatus(d.caseId, 'done')
      offerUndo({ label, undo: () => void changeCaseStatus(d.caseId, d.previous) })
    } else if (d.kind === 'anomaly') {
      hiddenAnomalies = new Set(hiddenAnomalies).add(d.sourceId)
      const show = () => {
        const next = new Set(hiddenAnomalies)
        next.delete(d.sourceId)
        hiddenAnomalies = next
      }
      offerUndo({
        label,
        undo: show,
        commit: () => {
          void dismissAnomaly(d.sourceId).then(show)
        },
      })
    } else if (d.kind === 'placed') {
      // Taking it from "Für dich" puts it with the other mails; undo puts it back.
      void bundleStore.apply(d.messageId, bundleTarget('other'), [], [])
      offerUndo({ label, undo: () => void bundleStore.apply(d.messageId, FOR_YOU, [], []) })
    } else {
      const before = turnMap.get(d.messageId)
      if (before) setTurnStatus(d.messageId, { ...before, status: 'done', follow_up_due: false })
      api.dismissTurn(d.messageId).catch((e) => {
        if (before) setTurnStatus(d.messageId, before)
        console.warn('Konversation konnte nicht entfernt werden', e)
      })
      offerUndo({
        label,
        undo: () => {
          if (before) setTurnStatus(d.messageId, before)
          api.restoreTurn(d.messageId).catch((e) => console.warn('Wiederherstellen fehlgeschlagen', e))
        },
      })
    }
  }

  const firstName = $derived(
    (overview as Overview | null)?.accounts
      .find((a) => a.display_name?.trim())
      ?.display_name?.trim()
      .split(/\s+/)[0] ?? null,
  )
  const bundleStore = new BundleStore()
  // One batched call for all mail "Heute" may show (newest first, capped; the
  // cap covers the 3000 mails of `inbox_since`).
  const PLACEMENT_CAP = 3_000
  const placementIds = $derived.by(() => {
    const ids = new Set<number>()
    for (const m of messagePool) if (m.folder_role === 'inbox') ids.add(m.id)
    for (const c of caseItems) for (const id of c.messageIds) ids.add(id)
    for (const id of turnMap.keys()) ids.add(id)
    return [...ids].sort((a, b) => b - a).slice(0, PLACEMENT_CAP)
  })
  const placementKey = $derived(placementIds.join(','))
  const poolSettled = $derived(api.isMock || (messagesLoaded && casesLoaded && recentLoaded))
  // The mail arrives from several sources one after the other, each changing
  // the id set; asking at every step would run the (slow) call several times
  // and show every intermediate result. Wait for the first complete set, then
  // coalesce changes that follow each other closely.
  $effect(() => {
    void placementKey
    if (!poolSettled) return
    const t = setTimeout(() => untrack(() => void bundleStore.loadPlacements(placementIds)), 150)
    return () => clearTimeout(t)
  })
  const todayModel = $derived(
    buildToday({
      cases: caseItems,
      sources: sourceItems.filter((s) => !hiddenAnomalies.has(s.id)),
      turns: turnMap,
      pool: messagePool.filter((m) => !hiddenMails.has(m.id)),
      since: todaySince,
      firstName,
      bundles: bundleStore.bundles,
      placements: bundleStore.placements,
    }),
  )
  const todayOpen = $derived(
    todayOpenId != null ? (messagePool.find((m) => m.id === todayOpenId) ?? null) : null,
  )

  function markSeenFromToday(id: number) {
    void api.recordInteraction(id, 'open')
    const m = messagePool.find((x) => x.id === id)
    if (m && !isSeen(m)) setFlag([id], 'seen', true)
  }

  function openFromToday(id: number) {
    todayOpenId = id
    markSeenFromToday(id)
  }

  onMount(() => {
    // The last visit of "Heute" counts from when the window closes, too.
    const onPageHide = () => {
      flushUndo()
      if (section === 'today') saveSince()
    }
    window.addEventListener('pagehide', onPageHide)
    refreshOverview()
    load()
    loadCases()
    void bundleStore.loadBundles()
    void refreshOutbox()
    const unlisteners = [
      api.onCasesChanged(() => {
        loadCases()
        void bundleStore.reload()
      }),
      api.onSync(handleSync),
      api.onLive((s) => (live = { ...live, [s.email]: s })),
      api.onOutbox(handleOutbox),
      api.onCloseRequested(() => void startClosing()),
      api.onActivity((a) => (watcherActive = { ...watcherActive, [a.email]: a.active })),
      // Background changes: refresh counts and the visible list, keeping the
      // selection (load() keeps it if the message still exists).
      api.onMailChanged(() => {
        refreshOverview()
        if (!searching) load()
      }),
    ]
    return () => {
      window.removeEventListener('pagehide', onPageHide)
      unlisteners.forEach((u) => u.then((f) => f()))
    }
  })
</script>

<svelte:window onkeydown={onKeydown} />

<div
  bind:this={appEl}
  class="app"
  class:resizing={resizing !== null}
  style:--sidebar-w="{sidebarWidth}px"
>
  <Sidebar
    {overview}
    {view}
    {section}
    needsYou={todayModel.forYou.length > 0}
    outbox={outboxShown.some((o) => o.state === 'failed') ? 'failed' : outboxShown.length ? 'waiting' : null}
    onshowoutbox={() => (outboxOpen = true)}
    onshowsafety={() => (safetyOpen = true)}
    casesActive={casesEntry && section === 'mail' && view.kind === 'unified' && !searching}
    {activeEmails}
    onselect={(v) => {
      selectedCaseId = null
      selectView(v)
    }}
    onselectsection={(s) => {
      selectedCaseId = null
      showSection(s)
    }}
    onshowcases={() => {
      selectedCaseId = null
      selectedId = null
      selectView({ kind: 'unified', role: 'inbox' })
      casesEntry = true
    }}
    onmanageaccounts={() => (accountDialogOpen = true)}
    onshowshortcuts={() => (shortcutsOpen = true)}
    oncontext={openContext}
  />

  <!-- A focusable separator is a widget (WAI-ARIA "window splitter"); Svelte's check does not know that. -->
  <!-- svelte-ignore a11y_no_noninteractive_tabindex, a11y_no_noninteractive_element_interactions -->
  <div
    class="col-resizer"
    class:active={resizing === 'sidebar'}
    role="separator"
    aria-orientation="vertical"
    aria-label="Seitenleiste vergrößern oder verkleinern"
    title="Ziehen oder Pfeiltasten zum Ändern der Breite (Doppelklick oder Pos1 setzt zurück)"
    tabindex="0"
    aria-valuenow={sidebarWidth}
    aria-valuemin={MIN_SIDEBAR_W}
    aria-valuemax={MAX_SIDEBAR_W}
    onkeydown={(e) => onResizeKey('sidebar', e)}
    onpointerdown={(e) => startResize('sidebar', e)}
    onpointermove={(e) => onResizeMove('sidebar', e)}
    onpointerup={() => stopResize('sidebar')}
    onpointercancel={() => stopResize('sidebar')}
    ondblclick={() => resetWidth('sidebar')}
  ></div>

  <main>
    <div class="toolbar">
      <label class="search">
        <Icon name="search" size={16} />
        <input
          bind:this={searchInput}
          bind:value={query}
          oninput={onSearchInput}
          type="search"
          placeholder="Alle Konten durchsuchen …"
          aria-label="Suche"
          spellcheck="false"
        />
        {#if !searching && shortcutsEnabled()}<kbd>/</kbd>{/if}
      </label>

      <div class="status" aria-live="polite">
        {#if api.isMock}<span class="mock">Testdaten</span>{/if}
        {#if liveRefused.length}
          <button
            class="refused"
            title={liveRefused
              .map(
                (s) =>
                  `${s.email}: Der Server nimmt die Anmeldung nicht an. Halcyon versucht es nicht weiter, bis du das Passwort neu eingibst.`,
              )
              .join('\n')}
            onclick={() => (accountDialogOpen = true)}
          >
            <span class="dot"></span>
            {liveRefused.length === 1
              ? `${accountLabel(liveRefused[0].email)}: Passwort prüfen`
              : `${liveRefused.length} Konten: Passwort prüfen`}
          </button>
        {:else if liveStates.length}
          <span
            class="live"
            class:offline={liveOffline.length > 0}
            title={liveStates
              .map((s) =>
                s.state === 'push'
                  ? `${s.email}: live`
                  : s.state === 'polling'
                    ? `${s.email}: wird alle 5 Minuten geprüft`
                    : `${s.email}: offline${s.state === 'offline' ? ` – ${s.error}` : ''}`,
              )
              .join('\n')}
          >
            <span class="dot"></span>
            {liveOffline.length ? `${liveOffline.length} offline` : 'Live'}
          </span>
        {/if}
        <span>{syncStatus}</span>
      </div>

      <button class="compose" onclick={newMessage} title={`Neue Nachricht${keyHint('C')}`}>
        <Icon name="compose" />
        <span>Verfassen</span>
      </button>
      <button
        class="sync"
        class:spinning={syncing}
        onclick={() => api.startSync()}
        disabled={syncing}
        title="Alle Konten abrufen"
      >
        <Icon name="sync" />
        <span>Abrufen</span>
      </button>
    </div>

    {#if errors.length}
      <div class="errors" role="alert">
        <ul>
          {#each errors as e}<li>{e}</li>{/each}
        </ul>
        <button class="close" onclick={() => (errors = [])} aria-label="Fehler ausblenden">
          <Icon name="x" size={16} />
        </button>
      </div>
    {/if}

    {#if section !== 'mail'}
      <div class="pane-slot full">
        {#if section === 'invoices'}
          <Invoices />
        {:else if todayOpen}
          <div class="pane-backbar">
            <button type="button" class="pane-backbtn" onclick={() => (todayOpenId = null)}>
              ← Zurück zu Heute
            </button>
          </div>
          <ReadingPane
            message={todayOpen}
            ontoggleread={toggleRead}
            ontoggleflag={toggleFlag}
            ondelete={(m) => deleteMessage(m)}
            onreply={reply}
            oneditdraft={editDraft}
            hasJunk={hasJunkFolder(todayOpen)}
            onjunk={junkMessage}
            onacknowledge={acknowledgePhishing}
          />
        {:else}
          <Today
            model={todayModel}
            bind:expandedKey={todayExpanded}
            findMessage={(id) => messagePool.find((m) => m.id === id) ?? null}
            onexpand={markSeenFromToday}
            ontoggleread={toggleRead}
            ontoggleflag={toggleFlag}
            ondelete={(m) => deleteMessage(m)}
            onreplyto={reply}
            onopen={openFromToday}
            onreply={(m) => reply(m, 'reply')}
            undo={pendingUndo}
            ondismiss={dismissFromToday}
            onundo={undoLast}
            {bundleStore}
            onofferundo={(label, undo) => offerUndo({ label, undo })}
            ondeletemails={deleteFromToday}
          />
        {/if}
        {#if composing}
          {#key composerKey}
            <Composer
              initial={composing.draft}
              draftId={composing.draftId}
              unsaved={composing.unsaved}
              session={composing.session}
              accounts={overview?.accounts ?? []}
              onsend={send}
              onclose={() => (composing = null)}
              onkept={keptDraft}
            />
          {/key}
        {/if}
      </div>
    {:else}
    <div bind:this={contentEl} class="content" style:--list-w="{listWidth}px">
      <MessageList
        bind:this={messageList}
        bind:picked
        canJunk={pickedMails.length > 0 && pickedMails.every(hasJunkFolder)}
        onread={(mails, on) => setFlagOn(mails, 'seen', on)}
        onflag={(mails, on) => setFlagOn(mails, 'flagged', on)}
        onjunk={junkPicked}
        ondelete={deletePicked}
        {title}
        messages={displayedMessages}
        {selectedId}
        {loading}
        showAccount={searching || view.kind === 'unified'}
        {highlightedIds}
        chatMode={!!activeCase}
        {sentReplies}
        turns={turnMap}
        onselect={(id) => {
          selectedId = id
          void api.recordInteraction(id, 'open')
        }}
        onclosecase={() => {
          selectedCaseId = null
          selectedId = null
        }}
      />
      <!-- svelte-ignore a11y_no_noninteractive_tabindex, a11y_no_noninteractive_element_interactions -->
      <div
        class="col-resizer"
        class:active={resizing === 'list'}
        role="separator"
        aria-orientation="vertical"
        aria-label="Nachrichtenliste vergrößern oder verkleinern"
        title="Ziehen oder Pfeiltasten zum Ändern der Breite (Doppelklick oder Pos1 setzt zurück)"
        tabindex="0"
    aria-valuenow={listWidth}
    aria-valuemin={MIN_LIST_W}
    aria-valuemax={900}
    onkeydown={(e) => onResizeKey('list', e)}
    onpointerdown={(e) => startResize('list', e)}
        onpointermove={(e) => onResizeMove('list', e)}
        onpointerup={() => stopResize('list')}
        onpointercancel={() => stopResize('list')}
        ondblclick={() => resetWidth('list')}
      ></div>
      <div class="pane-slot">
        {#if selected}
          <div class="pane-backbar">
            <button type="button" class="pane-backbtn" onclick={() => (selectedId = null)}>
              ← {activeCase ? `Zurück zu „${activeCase.title}“` : 'Zurück zu Vorgängen'}
            </button>
          </div>
          <ReadingPane
            message={selected}
            ontoggleread={toggleRead}
            ontoggleflag={toggleFlag}
            ondelete={(m) => deleteMessage(m)}
            onreply={reply}
            oneditdraft={editDraft}
            hasJunk={hasJunkFolder(selected)}
            onjunk={junkMessage}
            onacknowledge={acknowledgePhishing}
          />
        {:else}
          <CaseBoard
            cases={caseItems}
            categories={asideCategories}
            sources={sourceItems}
            {selectedCaseId}
            {hoveredCaseId}
            onselectcase={(id) => (selectedCaseId = id)}
            onhovercase={(id) => (hoveredCaseId = id)}
            onopenmessage={(id) => (selectedId = id)}
            onchangestatus={changeCaseStatus}
            onchangesourcemode={changeSourceMode}
            ondismissanomaly={dismissAnomaly}
            onremovesource={handleRemoveSource}
          />
        {/if}
        {#if composing}
          {#key composerKey}
            <Composer
              initial={composing.draft}
              draftId={composing.draftId}
              unsaved={composing.unsaved}
              session={composing.session}
              accounts={overview?.accounts ?? []}
              onsend={send}
              onclose={() => (composing = null)}
              onkept={keptDraft}
            />
          {/key}
        {/if}
      </div>
    </div>
    {/if}
  </main>
</div>

{#if motionLab && MotionLab}
  <MotionLab onclose={() => toggleMotionLab(false)} />
{/if}

{#if menu}
  <ContextMenu x={menu.x} y={menu.y} items={menu.items} onclose={() => (menu = null)} />
{/if}

{#if outboxOpen}
  <OutboxDialog
    entries={outbox}
    accounts={overview?.accounts ?? []}
    onclose={() => (outboxOpen = false)}
    onedit={async (id) => {
      if (await editOutgoing(id)) outboxOpen = false
    }}
    onretry={async (id) => {
      await api.retryOutgoing(id)
      await refreshOutbox()
    }}
    ondiscard={async (id) => {
      await api.discardOutgoing(id)
      await refreshOutbox()
    }}
  />
{/if}

{#if safetyOpen}
  <SafetyDialog onclose={() => (safetyOpen = false)} />
{/if}

{#if closing && (leaving.length > 0 || stuck.length > 0)}
  <ClosePrompt
    waiting={leaving.length}
    {stuck}
    onstay={stayOpen}
    onleave={() => api.closeApp()}
  />
{/if}

{#if confirmEmpty}
  {@const c = confirmEmpty}
  <div class="confirm-backdrop" role="presentation" onclick={() => (confirmEmpty = null)}>
    <div
      class="confirm-box"
      role="alertdialog"
      aria-labelledby="empty-title"
      tabindex="-1"
      onclick={(e) => e.stopPropagation()}
      onkeydown={(e) => e.key === 'Escape' && (confirmEmpty = null)}
    >
      <h2 id="empty-title">{c.name} leeren?</h2>
      <p>
        {c.total} Nachricht{c.total === 1 ? '' : 'en'} in „{c.name}" ({c.account}) werden endgültig gelöscht,
        auch auf dem Server. Das lässt sich nicht rückgängig machen.
      </p>
      <div class="confirm-actions">
        <button type="button" class="btn" onclick={() => (confirmEmpty = null)}>Abbrechen</button>
        <button type="button" class="btn danger" onclick={() => emptyNow(c.folderId)}>Endgültig löschen</button>
      </div>
    </div>
  </div>
{/if}

{#if toast}
  <div class="toast" class:failed={toast.kind === 'failed'} role="status" aria-live="polite">
    {#if toast.kind === 'undo'}
      {@const t = toast}
      {@const left = Math.max(0, Math.ceil((t.until - now) / 1000))}
      <span>„{t.subject || '(kein Betreff)'}" wird in {left} s gesendet.</span>
      <button type="button" class="toast-btn" onclick={() => undoSend(t.id)}>Rückgängig</button>
    {:else if toast.kind === 'failed'}
      {@const t = toast}
      <span>{t.text}</span>
      <button type="button" class="toast-btn" onclick={() => editFailed(t.id)}>Bearbeiten</button>
      <button type="button" class="toast-x" onclick={() => (toast = null)} aria-label="Schließen">
        <Icon name="x" size={14} />
      </button>
    {:else if toast.kind === 'kept'}
      {@const t = toast}
      <span>Als Entwurf gespeichert.</span>
      <button
        type="button"
        class="toast-btn"
        onclick={async () => {
          const { draft, draftId } = t
          toast = null
          openComposer(draft, await draftId)
        }}>Weiter schreiben</button
      >
    {:else}
      <span>{toast.text}</span>
    {/if}
  </div>
{/if}

{#if section === 'mail' && pendingUndo}
  <div class="toast undo" class:above={toast !== null} role="status">
    <span>{pendingUndo.label}</span>
    <button type="button" class="toast-btn" onclick={undoLast}>Rückgängig</button>
  </div>
{/if}

{#if confirmDelete}
  {@const mails = confirmDelete}
  {@const inTrash = mails.filter((m) => m.folder_role === 'trash').length}
  <div class="confirm-backdrop" role="presentation" onclick={() => (confirmDelete = null)}>
    <div
      class="confirm-box"
      role="alertdialog"
      aria-labelledby="confirm-title"
      tabindex="-1"
      onclick={(e) => e.stopPropagation()}
      onkeydown={(e) => e.key === 'Escape' && (confirmDelete = null)}
    >
      <h2 id="confirm-title">Endgültig löschen?</h2>
      <p>
        {#if mails.length === 1}
          „{mails[0].header.subject ?? '(kein Betreff)'}" liegt schon im Papierkorb und wird auch auf dem Server
          gelöscht. Das lässt sich nicht rückgängig machen.
        {:else if inTrash === mails.length}
          {inTrash} Mails liegen schon im Papierkorb und werden auch auf dem Server gelöscht. Das lässt sich nicht
          rückgängig machen.
        {:else}
          {inTrash} der {mails.length} ausgewählten Mails {inTrash === 1 ? 'liegt' : 'liegen'} schon im Papierkorb und
          {inTrash === 1 ? 'wird' : 'werden'} endgültig gelöscht, auch auf dem Server. Die übrigen kommen in den
          Papierkorb.
        {/if}
      </p>
      <div class="confirm-actions">
        <button type="button" class="btn" onclick={() => (confirmDelete = null)}>Abbrechen</button>
        <button type="button" class="btn danger" onclick={() => deleteConfirmed(mails)}>Endgültig löschen</button>
      </div>
    </div>
  </div>
{/if}

{#if shortcutsOpen}
  <ShortcutsDialog onclose={() => (shortcutsOpen = false)} />
{/if}

{#if accountDialogOpen}
  <AccountDialog
    onclose={() => (accountDialogOpen = false)}
    onchanged={async () => {
      await refreshOverview()
      await load()
    }}
  />
{/if}

<style>
  .pane-slot {
    position: relative;
    display: flex;
    flex-direction: column;
    min-width: 0;
    min-height: 0;
  }
  .pane-slot.full {
    flex: 1;
  }
  .pane-slot > :global(.pane),
  .pane-slot > :global(.today),
  .pane-slot > :global(.board) {
    flex: 1;
    min-height: 0;
  }
  .compose {
    display: flex;
    align-items: center;
    gap: 6px;
    padding: 6px 12px;
    border-radius: var(--radius);
    border: 1px solid var(--border);
    background: var(--surface);
    font-weight: 600;
  }
  .compose:hover {
    background: var(--hover);
  }
  .compose :global(svg) {
    color: var(--accent-text);
  }
  .toast {
    position: fixed;
    left: 50%;
    bottom: 20px;
    transform: translateX(-50%);
    z-index: 30;
    display: flex;
    align-items: center;
    gap: 12px;
    max-width: min(640px, calc(100vw - 32px));
    padding: 10px 14px;
    border-radius: 10px;
    background: var(--pitch-black);
    color: var(--snow);
    box-shadow: 0 8px 30px color-mix(in srgb, var(--pitch-black) 35%, transparent);
    font-size: 13px;
  }
  .toast.undo.above {
    bottom: 72px;
  }
  .toast.failed {
    background: color-mix(in srgb, var(--danger) 85%, var(--pitch-black));
  }
  .toast-btn {
    border: 0;
    background: none;
    color: var(--blue-green);
    font-weight: 700;
    padding: 2px 4px;
  }
  .toast.failed .toast-btn {
    color: #ffffff;
    text-decoration: underline;
  }
  .toast-x {
    border: 0;
    background: none;
    color: inherit;
    opacity: 0.8;
  }
  .confirm-backdrop {
    position: fixed;
    inset: 0;
    display: grid;
    place-items: center;
    background: color-mix(in srgb, var(--pitch-black) 40%, transparent);
    z-index: 20;
  }
  .confirm-box {
    max-width: 440px;
    padding: 18px 20px;
    border-radius: 12px;
    border: 1px solid var(--border);
    background: var(--surface-raised);
    box-shadow: 0 12px 40px color-mix(in srgb, var(--pitch-black) 30%, transparent);
  }
  .confirm-box h2 {
    margin: 0 0 8px;
    font-size: 16px;
  }
  .confirm-box p {
    margin: 0;
    font-size: 13px;
  }
  .confirm-actions {
    display: flex;
    gap: 8px;
    justify-content: flex-end;
    margin-top: 16px;
  }
  .btn {
    padding: 6px 12px;
    border-radius: var(--radius);
    border: 1px solid var(--border);
    background: var(--surface);
    font-weight: 600;
  }
  .btn.danger {
    background: var(--danger);
    border-color: transparent;
    color: #ffffff;
  }
  .pane-backbar {
    flex-shrink: 0;
    padding: 6px 16px;
    border-bottom: 1px solid var(--border);
    background: var(--surface);
  }
  .pane-backbtn {
    max-width: 100%;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
    border: 0;
    background: none;
    padding: 2px 4px;
    font-size: 12px;
    font-weight: 600;
    color: var(--accent-text);
  }
  .pane-backbtn:hover {
    text-decoration: underline;
  }
  .app {
    display: grid;
    grid-template-columns: clamp(180px, var(--sidebar-w, 240px), calc(100% - 648px)) 4px minmax(0, 1fr);
    height: 100%;
  }
  .app.resizing {
    cursor: col-resize;
    user-select: none;
  }
  .app.resizing .pane-slot {
    pointer-events: none;
  }
  .col-resizer {
    position: relative;
    cursor: col-resize;
    touch-action: none;
    background: transparent;
  }
  .col-resizer::after {
    content: '';
    position: absolute;
    inset: 0 1px;
    background: transparent;
    transition: background-color 0.12s ease;
  }
  .col-resizer:hover::after,
  .col-resizer.active::after {
    background: var(--highlight);
  }
  main {
    display: flex;
    flex-direction: column;
    min-width: 0;
    min-height: 0;
  }
  .toolbar {
    display: flex;
    align-items: center;
    gap: 12px;
    padding: 10px 16px;
    border-bottom: 1px solid var(--border);
  }
  .search {
    flex: 0 1 460px;
    display: flex;
    align-items: center;
    gap: 8px;
    padding: 6px 10px;
    border-radius: var(--radius);
    border: 1px solid var(--border);
    background: var(--surface);
    color: var(--text-muted);
  }
  /* The same ring as every other control (the input itself draws none). */
  .search:focus-within {
    border-color: var(--highlight);
    outline: 2px solid var(--highlight);
    outline-offset: 2px;
  }
  .search input {
    flex: 1;
    min-width: 0;
    border: 0;
    outline: 0;
    background: none;
    color: var(--text);
  }
  kbd {
    font-family: inherit;
    font-size: 11px;
    padding: 0 5px;
    border: 1px solid var(--border);
    border-radius: 4px;
  }
  .status {
    flex: 1;
    min-width: 0;
    display: flex;
    gap: 8px;
    align-items: center;
    justify-content: flex-end;
    font-size: 12px;
    color: var(--text-muted);
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
  }
  .live {
    display: inline-flex;
    align-items: center;
    gap: 5px;
    font-weight: 600;
    color: var(--accent-text);
  }
  .live .dot {
    width: 7px;
    height: 7px;
    border-radius: 50%;
    background: var(--blue-green);
  }
  .live.offline {
    color: var(--text-muted);
  }
  .live.offline .dot {
    background: var(--ochre);
  }
  .refused {
    display: flex;
    align-items: center;
    gap: 6px;
    padding: 2px 10px;
    border: 1px solid var(--ochre);
    border-radius: 99px;
    background: none;
    color: var(--text);
    font: inherit;
    font-weight: 600;
    cursor: pointer;
  }
  .refused .dot {
    width: 7px;
    height: 7px;
    border-radius: 50%;
    background: var(--ochre);
  }
  .mock {
    padding: 1px 8px;
    border-radius: 99px;
    background: color-mix(in srgb, var(--ochre) 30%, transparent);
    color: var(--text);
    font-weight: 600;
  }
  .sync {
    display: flex;
    align-items: center;
    gap: 6px;
    padding: 6px 12px;
    border: 0;
    border-radius: var(--radius);
    background: var(--accent-fill);
    color: var(--on-accent-fill);
    font-weight: 600;
  }
  .sync:hover:not(:disabled) {
    filter: brightness(1.08);
  }
  .sync:disabled {
    cursor: progress;
    opacity: 0.85;
  }
  .spinning :global(svg) {
    animation: spin 1s linear infinite;
  }
  @keyframes spin {
    to {
      transform: rotate(360deg);
    }
  }
  @media (prefers-reduced-motion: reduce) {
    .spinning :global(svg) {
      animation: none;
    }
  }
  .errors {
    display: flex;
    gap: 8px;
    align-items: flex-start;
    margin: 10px 16px 0;
    padding: 8px 12px;
    border-radius: var(--radius);
    border: 1px solid color-mix(in srgb, var(--danger) 50%, transparent);
    background: color-mix(in srgb, var(--danger) 10%, transparent);
    font-size: 13px;
  }
  .errors ul {
    flex: 1;
    margin: 0;
    padding-left: 16px;
  }
  .close {
    border: 0;
    background: none;
    color: var(--text-muted);
    padding: 2px;
  }
  .content {
    flex: 1;
    min-height: 0;
    display: grid;
    grid-template-columns: clamp(280px, var(--list-w, 380px), calc(100% - 364px)) 4px minmax(360px, 1fr);
  }
  .content > :global(*) {
    min-height: 0;
  }
</style>
