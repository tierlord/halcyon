<script lang="ts">
  import { onMount } from 'svelte'
  import { cubicOut } from 'svelte/easing'
  import { slide } from 'svelte/transition'
  import Icon from './Icon.svelte'
  import { getBrandLogo, subscribeLogos } from './brandLogos'
  import { holdsBack, logoAddress } from './phishing'
  import { keyHint } from './shortcuts.svelte'
  import { accountLabel, initials, listDate } from './format'
  import { isFlagged, isSeen, type MessageSummary, type MessageTurnInfo } from './types'

  let {
    title,
    messages,
    selectedId,
    loading,
    showAccount,
    highlightedIds = [],
    chatMode = false,
    sentReplies = new Map<string, MessageSummary[]>(),
    turns = new Map<number, MessageTurnInfo>(),
    picked = $bindable(new Set<number>()),
    canJunk = false,
    onselect,
    onclosecase,
    onread,
    onflag,
    onjunk,
    ondelete,
  }: {
    title: string
    messages: MessageSummary[]
    selectedId: number | null
    loading: boolean
    showAccount: boolean
    highlightedIds?: number[]
    chatMode?: boolean
    sentReplies?: Map<string, MessageSummary[]>
    turns?: Map<number, MessageTurnInfo>
    /** Mails picked to be handled together; independent of the opened one. */
    picked?: Set<number>
    /** Every account of the picked mails has a spam folder to move them to. */
    canJunk?: boolean
    onselect: (id: number) => void
    onclosecase?: () => void
    onread: (mails: MessageSummary[], on: boolean) => void
    onflag: (mails: MessageSummary[], on: boolean) => void
    onjunk: (mails: MessageSummary[]) => void
    ondelete: (mails: MessageSummary[]) => void
  } = $props()

  let listEl: HTMLUListElement | undefined = $state()
  let logoVersion = $state(0)
  let expandedThreadKeys = $state<Set<string>>(new Set())

  const reduceMotion = window.matchMedia('(prefers-reduced-motion: reduce)').matches
  const EXPAND_MS = reduceMotion ? 0 : 180

  onMount(() =>
    subscribeLogos(() => {
      logoVersion += 1
    }),
  )

  // Keep the selected row visible during keyboard navigation.
  $effect(() => {
    if (selectedId == null || !listEl) return
    listEl.querySelector(`[data-id="${selectedId}"]`)?.scrollIntoView({ block: 'nearest' })
  })

  interface ThreadGroup {
    key: string
    items: MessageSummary[]
    latest: MessageSummary
    isThread: boolean
    hasUnread: boolean
    hasFlagged: boolean
    hasAttachments: boolean
    participants: string
  }

  function normMsgId(raw: string | null | undefined): string | null {
    if (!raw) return null
    const cleaned = raw.trim().replace(/^<|>$/g, '').toLowerCase()
    return cleaned || null
  }

  function cleanSubject(raw: string | null | undefined): string {
    if (!raw) return '(kein Betreff)'
    let s = raw.trim()
    while (/^(re|aw|wg|fw|fwd)\s*:\s*/i.test(s)) {
      s = s.replace(/^(re|aw|wg|fw|fwd)\s*:\s*/i, '').trim()
    }
    return s || '(kein Betreff)'
  }

  function senderLabel(m: MessageSummary): string {
    if (m.folder_role === 'sent') return 'Du'
    return m.header.from_name?.trim() || m.header.from_addr || 'Unbekannt'
  }

  function turnBadge(m: MessageSummary): { label: string; urgent: boolean; reason: string } | null {
    const t = turns.get(m.id)
    if (!t) return null
    if (t.status === 'needs_you') {
      return { label: 'Am Zug', urgent: true, reason: t.reason }
    }
    if (t.status === 'waiting' && t.follow_up_due) {
      return { label: 'Nachfassen?', urgent: false, reason: t.reason }
    }
    return null
  }

  const threadGroups = $derived.by((): ThreadGroup[] => {
    if (chatMode) return []
    const n = messages.length
    if (n === 0) return []

    // Union-Find to group messages connected by Message-ID / In-Reply-To / References.
    const parent = Array.from({ length: n }, (_, i) => i)
    const find = (x: number): number => {
      while (parent[x] !== x) {
        parent[x] = parent[parent[x]]
        x = parent[x]
      }
      return x
    }
    const union = (a: number, b: number) => {
      const ra = find(a)
      const rb = find(b)
      if (ra !== rb) parent[rb] = ra
    }

    const byRfcId = new Map<string, number>()
    for (let i = 0; i < n; i++) {
      const mid = normMsgId(messages[i].header.message_id)
      if (mid && !byRfcId.has(mid)) {
        byRfcId.set(mid, i)
      }
    }

    const byRefToken = new Map<string, number>()
    for (let i = 0; i < n; i++) {
      const h = messages[i].header
      const tokens = [h.in_reply_to, ...h.references]
        .map(normMsgId)
        .filter((t): t is string => t != null)
      for (const tok of tokens) {
        const direct = byRfcId.get(tok)
        if (direct != null) union(i, direct)
        const prev = byRefToken.get(tok)
        if (prev != null) {
          union(i, prev)
        } else {
          byRefToken.set(tok, i)
        }
      }
    }

    const buckets = new Map<number, MessageSummary[]>()
    for (let i = 0; i < n; i++) {
      const root = find(i)
      const list = buckets.get(root) ?? []
      list.push(messages[i])
      buckets.set(root, list)
    }

    const groups: ThreadGroup[] = []
    for (const baseItems of buckets.values()) {
      const seenIds = new Set(baseItems.map((m) => m.id))
      const combined = [...baseItems]

      // Merge any sent replies whose In-Reply-To points into this thread.
      for (const m of baseItems) {
        const rawMid = m.header.message_id
        if (!rawMid) continue
        const reps = sentReplies.get(rawMid) ?? []
        for (const rep of reps) {
          if (!seenIds.has(rep.id)) {
            seenIds.add(rep.id)
            combined.push(rep)
          }
        }
      }

      combined.sort((a, b) => (a.header.date ?? 0) - (b.header.date ?? 0))
      const latest = combined[combined.length - 1]
      const names: string[] = []
      for (const m of combined) {
        const label = senderLabel(m)
        if (!names.includes(label)) names.push(label)
      }

      groups.push({
        key: `t-${combined[0].id}`,
        items: combined,
        latest,
        isThread: combined.length >= 2,
        hasUnread: combined.some((m) => !isSeen(m)),
        hasFlagged: combined.some((m) => isFlagged(m)),
        hasAttachments: combined.some((m) => m.has_attachments),
        participants: names.join(', '),
      })
    }

    groups.sort((a, b) => (b.latest.header.date ?? 0) - (a.latest.header.date ?? 0))
    return groups
  })

  /** The mail whose sender stands for a thread: the other side, best one with a logo. */
  function faceOf(group: ThreadGroup): MessageSummary {
    const incoming = group.items.filter((m) => m.folder_role !== 'sent')
    return incoming.find((m) => m.header.dmarc_pass && !holdsBack(m)) ?? incoming.at(-1) ?? group.latest
  }

  /** Only a verified sender gets a logo; anyone else keeps the initials. */
  function logoOf(m: MessageSummary) {
    void logoVersion
    return m.folder_role !== 'sent' && m.header.dmarc_pass ? getBrandLogo(logoAddress(m)) : null
  }

  function toggleThread(key: string) {
    const next = new Set(expandedThreadKeys)
    if (next.has(key)) {
      next.delete(key)
    } else {
      next.add(key)
    }
    expandedThreadKeys = next
  }

  function isExpanded(group: ThreadGroup): boolean {
    return (
      group.isThread && (expandedThreadKeys.has(group.key) || group.items.some((m) => m.id === selectedId))
    )
  }

  // ----- picking several mails ---------------------------------------------

  /**
   * Own replies are only shown along with a thread; they live in the Sent
   * folder. Picking the thread must not take them, or deleting it in the
   * inbox would delete sent mail too.
   */
  const listedIds = $derived(new Set(messages.map((m) => m.id)))
  const pickedMails = $derived(messages.filter((m) => picked.has(m.id)))
  const allPicked = $derived(messages.length > 0 && pickedMails.length === messages.length)
  const anyUnread = $derived(pickedMails.some((m) => !isSeen(m)))
  const allFlagged = $derived(pickedMails.length > 0 && pickedMails.every(isFlagged))

  function idsOf(group: ThreadGroup): number[] {
    return group.items.filter((m) => listedIds.has(m.id)).map((m) => m.id)
  }

  /** What is on screen from top to bottom; a folded thread is one row. */
  const rows = $derived.by((): number[][] => {
    if (chatMode) return messages.map((m) => [m.id])
    return threadGroups.flatMap((g) => (isExpanded(g) ? idsOf(g).map((id) => [id]) : [idsOf(g)]))
  })

  // A range runs from the anchor to the head. What was picked before it began
  // stays picked, so the range can shrink again without losing the rest.
  let anchorId: number | null = null
  let headId: number | null = null
  let beforeRange = new Set<number>()

  function rowOf(id: number | null): number {
    return id == null ? -1 : rows.findIndex((r) => r.includes(id))
  }

  function toggle(ids: number[]) {
    if (ids.length === 0) return
    const next = new Set(pickedMails.map((m) => m.id))
    const on = !ids.every((id) => next.has(id))
    for (const id of ids) {
      if (on) next.add(id)
      else next.delete(id)
    }
    picked = next
    beforeRange = next
    anchorId = headId = ids[0]
  }

  function pickRange(ids: number[]) {
    if (ids.length === 0) return
    // Nothing picked yet: the range starts at the mail being read.
    if (pickedMails.length === 0 || rowOf(anchorId) < 0) {
      beforeRange = new Set(pickedMails.map((m) => m.id))
      anchorId = rowOf(selectedId) >= 0 ? selectedId : ids[0]
    }
    const from = rowOf(anchorId)
    const at = ids.map(rowOf)
    const range = rows.slice(Math.min(from, ...at), Math.max(from, ...at) + 1).flat()
    headId = ids[0]
    picked = new Set([...beforeRange, ...range])
  }

  function onRowClick(e: MouseEvent, ids: number[], open: () => void) {
    if (e.shiftKey) {
      pickRange(ids)
    } else if (e.ctrlKey || e.metaKey) {
      // As in other mail programs, the mail being read counts as the first one.
      if (pickedMails.length === 0 && selectedId != null && listedIds.has(selectedId) && !ids.includes(selectedId)) {
        picked = new Set([selectedId])
      }
      toggle(ids)
    } else {
      open()
    }
  }

  /** Shift+click would otherwise mark text between the two rows. */
  function onListMouseDown(e: MouseEvent) {
    if (e.shiftKey) e.preventDefault()
  }

  /** Shift+arrow: moves the end of the range by one row. */
  export function extendPick(delta: number) {
    if (rows.length === 0) return
    const fresh = pickedMails.length === 0 || rowOf(headId) < 0
    const from = rowOf(fresh ? selectedId : headId)
    const to = from < 0 ? 0 : Math.min(rows.length - 1, Math.max(0, from + delta))
    pickRange(rows[to])
    listEl?.querySelector(`[data-row~="${rows[to][0]}"]`)?.scrollIntoView({ block: 'nearest' })
  }

  export function togglePick(id: number) {
    if (listedIds.has(id)) toggle([id])
  }

  export function pickAll() {
    picked = new Set(listedIds)
    beforeRange = picked
    anchorId = headId = null
  }
</script>

{#snippet pick(ids: number[], label: string)}
  {@const count = ids.filter((id) => picked.has(id)).length}
  <button
    type="button"
    class="pick"
    class:on={count > 0}
    role="checkbox"
    aria-checked={count === 0 ? false : count === ids.length ? true : 'mixed'}
    aria-label={`Auswählen: ${label}`}
    title="Auswählen (Umschalt+Klick wählt alles dazwischen)"
    onclick={(e) => (e.shiftKey ? pickRange(ids) : toggle(ids))}
  >
    <span class="box" aria-hidden="true">
      {#if count === ids.length}<Icon name="check" size={13} />{:else if count > 0}<span class="part"></span>{/if}
    </span>
  </button>
{/snippet}

{#snippet face(m: MessageSummary)}
  {@const logo = logoOf(m)}
  <span class="brand" class:initials={!logo} style:background={logo?.bg ?? undefined} aria-hidden="true">
    {#if logo}
      <img
        src={logo.dataUrl}
        alt=""
        class:opaque={!logo.padded}
        style:transform={logo.scale !== 1 ? `scale(${logo.scale})` : undefined}
      />
    {:else}
      {initials(m.header.from_name?.trim() || null, m.header.from_addr)}
    {/if}
  </span>
{/snippet}

<section class="list" aria-label={title}>
  <header class:picking={pickedMails.length > 0}>
    {#if pickedMails.length > 0}
    {@const n = pickedMails.length}
    <div class="pick-bar" role="toolbar" aria-label="Ausgewählte Mails">
      <button type="button" class="tool" onclick={() => (picked = new Set())} title="Auswahl aufheben (Esc)" aria-label="Auswahl aufheben">
        <Icon name="x" size={16} />
      </button>
      <span class="pick-count" role="status">{n}<span class="pick-word">&nbsp;ausgewählt</span></span>
      {#if !allPicked}
        <button type="button" class="pick-all" onclick={pickAll} title="Alle in dieser Liste auswählen (Strg+A)">Alle</button>
      {/if}
      <span class="pick-gap"></span>
      <button
        type="button"
        class="tool"
        onclick={() => onread(pickedMails, anyUnread)}
        title={(anyUnread ? 'Als gelesen markieren' : 'Als ungelesen markieren') + keyHint('U')}
        aria-label={anyUnread ? 'Als gelesen markieren' : 'Als ungelesen markieren'}
      >
        <Icon name={anyUnread ? 'mailopen' : 'mail'} size={17} />
      </button>
      <button
        type="button"
        class="tool"
        onclick={() => onflag(pickedMails, !allFlagged)}
        title={(allFlagged ? 'Markierung entfernen' : 'Markieren') + keyHint('S')}
        aria-label={allFlagged ? 'Markierung entfernen' : 'Markieren'}
      >
        <Icon name="star" size={17} filled={allFlagged} />
      </button>
      {#if canJunk}
        <button
          type="button"
          class="tool"
          onclick={() => onjunk(pickedMails)}
          title="In den Spam-Ordner"
          aria-label="In den Spam-Ordner"
        >
          <Icon name="warning" size={17} />
        </button>
      {/if}
      <button
        type="button"
        class="tool danger"
        onclick={() => ondelete(pickedMails)}
        title="Löschen (Entf)"
        aria-label="Löschen"
      >
        <Icon name="trash" size={17} />
      </button>
    </div>
    {:else}
    <div class="head-left">
      {#if chatMode && onclosecase}
        <button type="button" class="back-btn" onclick={onclosecase} title="Zurück zur normalen Liste">
          ←
        </button>
      {/if}
      <h1>{title}</h1>
    </div>
    <span class="meta">{loading ? 'Lädt …' : `${messages.length} Nachrichten`}</span>
    {/if}
  </header>

  {#if !loading && messages.length === 0}
    <p class="empty">Hier ist nichts. Herrlich ruhig.</p>
  {/if}

  <!-- svelte-ignore a11y_no_noninteractive_element_interactions -->
  <ul
    bind:this={listEl}
    class:chat-list={chatMode}
    class:picking={pickedMails.length > 0}
    aria-label={title}
    onmousedown={onListMouseDown}
  >
    {#if chatMode}
      {#each messages as m (m.id)}
        {@const unread = !isSeen(m)}
        {@const isOutgoing = m.folder_role === 'sent'}
        <li
          data-id={m.id}
          class:selected={m.id === selectedId}
          class:unread
          class:case-highlighted={highlightedIds.includes(m.id)}
          class:chat-in={!isOutgoing}
          class:chat-out={isOutgoing}
          class:picked={picked.has(m.id)}
          data-row={m.id}
        >
          {@render pick([m.id], m.header.subject ?? '(kein Betreff)')}
          <button
            class="row"
            aria-current={m.id === selectedId ? 'true' : undefined}
            onclick={(e) => onRowClick(e, [m.id], () => onselect(m.id))}
          >
            <span class="dot" aria-hidden="true"></span>{#if unread}<span class="sr-only">Ungelesen: </span>{/if}
            {@render face(m)}
            <span class="from">
              {#if isOutgoing}Du · Gesendet{:else}{m.header.from_name ?? m.header.from_addr ?? 'Unbekannt'}{/if}
            </span>
            <time>
              {#if isFlagged(m)}<span class="flag" title="Markiert"><Icon name="star" size={12} filled /></span>{/if}
              {listDate(m.header.date)}
            </time>
            <span class="subject">
              {#if m.has_attachments}<Icon name="paperclip" size={13} />{/if}
              {m.header.subject ?? '(kein Betreff)'}{#if m.preview}<span class="preview"> – {m.preview}</span>{/if}
            </span>
          </button>
        </li>
      {/each}
    {:else}
      {#each threadGroups as group (group.key)}
        {@const m = group.latest}
        {@const badge = turnBadge(m)}
        {@const expanded = isExpanded(group)}
        {@const ids = idsOf(group)}
        {@const isHighlighted = group.items.some((item) => highlightedIds.includes(item.id))}

        {#if !group.isThread}
          {@const unread = !isSeen(m)}
          <li
            data-id={m.id}
            class:selected={m.id === selectedId}
            class:unread
            class:case-highlighted={isHighlighted}
            class:picked={picked.has(m.id)}
            data-row={m.id}
          >
            {@render pick(ids, m.header.subject ?? '(kein Betreff)')}
            <button
              class="row"
              aria-current={m.id === selectedId ? 'true' : undefined}
              onclick={(e) => onRowClick(e, ids, () => onselect(m.id))}
            >
              <span class="dot" aria-hidden="true"></span>{#if unread}<span class="sr-only">Ungelesen: </span>{/if}
              {@render face(faceOf(group))}
              <span class="from">
                {m.header.from_name ?? m.header.from_addr ?? 'Unbekannt'}
                {#if badge}
                  <span class="turn-chip" class:urgent={badge.urgent} title={badge.reason}>{badge.label}</span>
                {/if}
              </span>
              <time>
                {#if isFlagged(m)}<span class="flag" title="Markiert"><Icon name="star" size={12} filled /></span>{/if}
                {listDate(m.header.date)}
              </time>
              <span class="subject">
                {#if m.has_attachments}<Icon name="paperclip" size={13} />{/if}
                {m.header.subject ?? '(kein Betreff)'}{#if m.preview}<span class="preview"> – {m.preview}</span>{/if}
              </span>
              {#if showAccount}<span class="account">{accountLabel(m.account_email)}</span>{/if}
            </button>
          </li>
        {:else}
          <li
            class="thread-item"
            class:expanded
            class:unread={group.hasUnread}
            class:case-highlighted={isHighlighted}
            class:picked={ids.length > 0 && ids.every((id) => picked.has(id))}
            data-row={expanded ? undefined : ids.join(' ')}
          >
            {#if ids.length > 0}
              {@render pick(ids, `Unterhaltung ${cleanSubject(m.header.subject)}`)}
            {/if}
            <button
              type="button"
              class="row thread-toggle"
              onclick={(e) => onRowClick(e, ids, () => toggleThread(group.key))}
              aria-expanded={expanded}
              title={expanded ? 'Unterhaltung zuklappen' : 'Unterhaltung aufklappen'}
            >
              <span class="dot" aria-hidden="true"></span>{#if group.hasUnread}<span class="sr-only">Ungelesen: </span>{/if}
              <span class="thread-chevron" class:rotated={expanded} aria-hidden="true">
                <Icon name="chevronRight" size={13} />
              </span>
              {@render face(faceOf(group))}
              <span class="from">
                {group.participants}
                {#if badge}
                  <span class="turn-chip" class:urgent={badge.urgent} title={badge.reason}>{badge.label}</span>
                {/if}
              </span>
              <time>
                {#if group.hasFlagged}<span class="flag" title="Markiert"><Icon name="star" size={12} filled /></span>{/if}
                {listDate(m.header.date)}
              </time>
              <span class="subject">
                {#if group.hasAttachments}<Icon name="paperclip" size={13} />{/if}
                {cleanSubject(m.header.subject)}{#if !expanded && m.preview}<span class="preview"> – {m.preview}</span>{/if}
              </span>
              {#if showAccount && !expanded}<span class="account">{accountLabel(m.account_email)}</span>{/if}
            </button>

            {#if !expanded}
              <div class="thread-stack-lip" aria-hidden="true"></div>
            {:else}
              <div class="thread-messages" transition:slide={{ duration: EXPAND_MS, easing: cubicOut }}>
                {#each group.items as item (item.id)}
                  {@const itemUnread = !isSeen(item)}
                  {@const isOutgoing = item.folder_role === 'sent'}
                  <button
                    type="button"
                    data-id={item.id}
                    class="thread-msg"
                    class:in={!isOutgoing}
                    class:out={isOutgoing}
                    class:selected={item.id === selectedId}
                    class:unread={itemUnread}
                    class:picked={picked.has(item.id)}
                    data-row={item.id}
                    aria-current={item.id === selectedId ? 'true' : undefined}
                    onclick={(e) => onRowClick(e, listedIds.has(item.id) ? [item.id] : [], () => onselect(item.id))}
                  >
                    <div class="thread-msg-top">
                      <span class="thread-msg-sender">
                        {#if itemUnread}<span class="inline-dot" aria-hidden="true"></span><span class="sr-only">Ungelesen: </span>{/if}
                        {isOutgoing ? 'Du · Gesendet' : (item.header.from_name ?? item.header.from_addr ?? 'Unbekannt')}
                      </span>
                      <time>
                        {#if item.has_attachments}<Icon name="paperclip" size={11} />{/if}
                        {listDate(item.header.date)}
                      </time>
                    </div>
                    <div class="thread-msg-preview">
                      {item.preview ?? item.header.subject ?? '(kein Text)'}
                    </div>
                  </button>
                {/each}
              </div>
            {/if}
          </li>
        {/if}
      {/each}
    {/if}
  </ul>
</section>

<style>
  .list {
    container-type: inline-size;
    display: flex;
    flex-direction: column;
    min-width: 0;
    border-right: 1px solid var(--border);
    background: var(--bg);
  }
  header {
    display: flex;
    align-items: baseline;
    justify-content: space-between;
    gap: 12px;
    padding: 16px 18px 10px;
  }
  h1 {
    margin: 0;
    font-size: 18px;
    font-weight: 650;
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
  }
  .meta {
    color: var(--text-muted);
    font-size: 12px;
    white-space: nowrap;
  }
  .empty {
    padding: 40px 18px;
    text-align: center;
    color: var(--text-muted);
  }
  ul {
    list-style: none;
    margin: 0;
    padding: 0 8px 12px;
    overflow-y: auto;
    flex: 1;
  }
  li > .row {
    position: relative;
    overflow: hidden;
    width: 100%;
    display: grid;
    grid-template-columns: 12px 32px 1fr auto;
    grid-template-areas:
      'dot brand from date'
      'sub-left brand subject account';
    column-gap: 10px;
    row-gap: 2px;
    align-items: center;
    padding: 9px 10px;
    border: 0;
    border-radius: var(--radius);
    background: none;
    text-align: left;
  }
  .brand {
    grid-area: brand;
    position: relative;
    z-index: 1;
    width: 32px;
    height: 32px;
    border-radius: var(--radius);
    border: 1px solid var(--border);
    background: var(--surface);
    display: flex;
    align-items: center;
    justify-content: center;
    overflow: hidden;
    flex-shrink: 0;
  }
  .brand.initials {
    border-color: transparent;
    background: color-mix(in srgb, var(--blue-slate) 24%, var(--surface));
    color: var(--text);
    font-size: 12px;
    font-weight: 650;
  }
  .brand img {
    width: 22px;
    height: 22px;
    object-fit: contain;
    display: block;
  }
  .brand img.opaque {
    width: 100%;
    height: 100%;
    object-fit: cover;
    border-radius: calc(var(--radius) - 1px);
  }
  .dot,
  .from,
  time,
  .subject,
  .account {
    position: relative;
    z-index: 1;
  }
  li > .row:hover {
    background: var(--hover);
  }
  li.selected > .row {
    background: var(--selection);
    box-shadow: inset 3px 0 0 var(--highlight);
  }
  .dot {
    grid-area: dot;
    justify-self: center;
    width: 8px;
    height: 8px;
    border-radius: 50%;
  }
  .unread .dot {
    background: var(--unread);
  }
  .from {
    grid-area: from;
    min-width: 0;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .unread .from,
  .unread .subject {
    font-weight: 650;
  }
  time {
    grid-area: date;
    justify-self: end;
    display: inline-flex;
    align-items: center;
    gap: 3px;
    font-size: 12px;
    color: var(--text-muted);
    white-space: nowrap;
  }
  .flag {
    color: var(--attention-text);
    margin-right: 2px;
    vertical-align: -1px;
  }
  .unread time {
    color: var(--accent-text);
    font-weight: 600;
  }
  .subject {
    grid-area: subject;
    min-width: 0;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
    color: var(--text-muted);
  }
  .unread .subject {
    color: var(--text);
  }
  .subject :global(svg) {
    vertical-align: -2px;
    color: var(--text-muted);
  }
  .preview {
    font-weight: 400;
    color: var(--text-muted);
  }
  .account {
    grid-area: account;
    justify-self: end;
    font-size: 11px;
    padding: 0 6px;
    border-radius: 99px;
    border: 1px solid var(--border);
    color: var(--text-muted);
    white-space: nowrap;
  }
  .head-left {
    display: flex;
    align-items: center;
    gap: 8px;
    min-width: 0;
  }
  .back-btn {
    border: 1px solid var(--border);
    background: var(--surface);
    border-radius: var(--radius);
    padding: 2px 8px;
    font-size: 13px;
    color: var(--accent-text);
  }
  .back-btn:hover {
    background: var(--hover);
  }
  li.case-highlighted > .row,
  li.thread-item.case-highlighted {
    background: color-mix(in srgb, var(--highlight) 12%, transparent);
    box-shadow: inset 3px 0 0 var(--highlight);
  }

  /* Thread item: unified header with animated chevron + sliding body */
  .thread-item {
    margin: 3px 0 6px;
    transition: margin 180ms cubic-bezier(0.22, 1, 0.36, 1);
  }
  .thread-item.expanded {
    margin: 6px 0;
    border: 1px solid var(--border);
    border-radius: var(--radius);
    background: var(--surface);
    overflow: hidden;
  }
  .thread-item:not(.expanded) > .thread-toggle {
    border: 1px solid var(--border);
    background: var(--surface-raised);
  }
  .thread-item.expanded > .thread-toggle {
    border-radius: 0;
    border-bottom: 1px solid var(--border);
  }
  .thread-chevron {
    grid-area: sub-left;
    position: relative;
    z-index: 1;
    justify-self: center;
    display: inline-flex;
    color: var(--text-muted);
    transition: transform 180ms cubic-bezier(0.22, 1, 0.36, 1);
  }
  .thread-chevron.rotated {
    transform: rotate(90deg);
  }
  .thread-stack-lip {
    height: 5px;
    margin: 2px 10px 0;
    border-left: 1px solid var(--border);
    border-right: 1px solid var(--border);
    border-bottom: 1px solid var(--border);
    border-bottom-left-radius: 6px;
    border-bottom-right-radius: 6px;
    background: var(--surface);
  }
  .thread-messages {
    display: flex;
    flex-direction: column;
    gap: 6px;
    padding: 8px;
  }
  .thread-msg {
    display: flex;
    flex-direction: column;
    gap: 2px;
    padding: 7px 10px;
    border: 1px solid var(--border);
    border-radius: var(--radius);
    text-align: left;
  }
  .thread-msg.in {
    max-width: 92%;
    margin-right: auto;
    background: var(--surface-raised);
  }
  .thread-msg.out {
    max-width: 86%;
    margin-left: auto;
    background: var(--selection);
  }
  .thread-msg:hover {
    border-color: var(--highlight);
  }
  .thread-msg.selected {
    border-color: var(--highlight);
    box-shadow: inset 3px 0 0 var(--highlight);
  }
  .thread-msg-top {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 10px;
    font-size: 11px;
  }
  .thread-msg-sender {
    display: inline-flex;
    align-items: center;
    gap: 5px;
    font-weight: 600;
    color: var(--text);
    min-width: 0;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .thread-msg.unread .thread-msg-sender {
    font-weight: 700;
  }
  .inline-dot {
    width: 6px;
    height: 6px;
    border-radius: 50%;
    background: var(--unread);
    flex-shrink: 0;
  }
  .thread-msg-preview {
    font-size: 12px;
    color: var(--text-muted);
    display: -webkit-box;
    -webkit-line-clamp: 2;
    line-clamp: 2;
    -webkit-box-orient: vertical;
    overflow: hidden;
  }

  /* Picking several mails. The box covers the sender's picture and shows on
     hover, on focus and while anything is picked. */
  li {
    position: relative;
  }
  .pick {
    position: absolute;
    /* Row padding, dot column and gap; the pictures keep their place. */
    left: 32px;
    top: 9px;
    z-index: 2;
    width: 32px;
    height: 40px;
    display: grid;
    place-items: center;
    padding: 0;
    border: 0;
    border-radius: var(--radius);
    background: var(--bg);
    opacity: 0;
    transition: opacity 0.12s ease;
  }
  .pick:hover,
  .pick:focus-visible,
  li:hover > .pick,
  .picking .pick {
    opacity: 1;
  }
  /* The row's own background, so the picture below does not shine through. */
  li:hover > .pick {
    background: var(--hover);
  }
  li.selected > .pick,
  li.picked > .pick {
    background: var(--selection);
  }
  .thread-item > .pick {
    background: var(--surface-raised);
  }
  /* A folded thread's row has a border, which moves its picture by 1px. */
  .thread-item:not(.expanded) > .pick {
    left: 33px;
    top: 10px;
  }
  .thread-item.expanded > .pick {
    background: var(--surface);
  }
  .thread-item:hover > .pick {
    background: var(--hover);
  }
  .thread-item.picked > .pick {
    background: var(--selection);
  }
  .box {
    width: 18px;
    height: 18px;
    display: grid;
    place-items: center;
    border: 1.5px solid var(--text-muted);
    border-radius: 5px;
    background: var(--surface-raised);
  }
  .pick.on .box {
    border-color: var(--accent-fill);
    background: var(--accent-fill);
    color: var(--on-accent-fill);
  }
  .part {
    width: 8px;
    height: 2px;
    border-radius: 1px;
    background: currentColor;
  }
  li.picked > .row,
  li.thread-item.picked > .row,
  .thread-msg.picked {
    background: var(--selection);
  }
  /* Same height as the title it replaces, so no row moves under the pointer. */
  header {
    box-sizing: border-box;
    height: 52px;
  }
  header.picking {
    align-items: center;
    padding-block: 10px;
  }
  .pick-bar {
    flex: 1;
    min-width: 0;
    display: flex;
    align-items: center;
    gap: 2px;
    margin: 0 -8px;
  }
  .pick-count {
    font-weight: 650;
    white-space: nowrap;
    margin: 0 4px;
  }
  .pick-gap {
    flex: 1;
  }
  .tool,
  .pick-all {
    flex: none;
    height: 32px;
    border: 0;
    border-radius: var(--radius);
    background: none;
    color: var(--accent-text);
  }
  .tool {
    width: 32px;
    display: grid;
    place-items: center;
    padding: 0;
  }
  .pick-all {
    padding: 0 8px;
    font-size: 13px;
    font-weight: 600;
  }
  .tool:hover,
  .pick-all:hover {
    background: var(--hover);
  }
  .tool.danger {
    color: var(--danger);
  }
  @container (max-width: 330px) {
    .pick-word {
      position: absolute;
      clip-path: inset(50%);
      width: 1px;
      height: 1px;
      overflow: hidden;
    }
  }
  @media (prefers-reduced-motion: reduce) {
    .pick {
      transition: none;
    }
  }

  /* Case chat mode */
  li.chat-out > .pick {
    /* The bubble is 86% wide and sits on the right. */
    left: calc(14% + 32px);
  }
  ul.chat-list {
    display: flex;
    flex-direction: column;
    gap: 8px;
    padding-top: 6px;
  }
  li.chat-in > .row {
    max-width: 92%;
    margin-right: auto;
    background: var(--surface-raised);
    border: 1px solid var(--border);
  }
  li.chat-out > .row {
    max-width: 86%;
    margin-left: auto;
    background: var(--selection);
    border: 1px solid var(--border);
  }
  .turn-chip {
    font-size: 10px;
    font-weight: 650;
    padding: 1px 6px;
    border-radius: 99px;
    margin-left: 6px;
    vertical-align: 1px;
    border: 1px solid var(--border);
    background: var(--surface);
    color: var(--text-muted);
  }
  .turn-chip.urgent {
    background: color-mix(in srgb, var(--ochre) 20%, transparent);
    border-color: var(--ochre);
    color: var(--text);
  }
</style>
