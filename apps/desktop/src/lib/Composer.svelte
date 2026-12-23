<script lang="ts">
  import { onDestroy, onMount } from 'svelte'
  import * as api from './api'
  import { formatSize } from './fileSize'
  import Icon from './Icon.svelte'
  import RecipientInput from './RecipientInput.svelte'
  import { formatRecipients, parseRecipients } from './recipients'
  import type { AccountInfo, Draft, DraftFile, Recipient } from './types'

  let {
    initial,
    draftId = null,
    unsaved = false,
    session = 0,
    accounts,
    onsend,
    onclose,
    onkept,
  }: {
    initial: Draft
    /** The saved draft this editor continues, if any (maybe still being saved). */
    draftId?: number | null | Promise<number | null>
    /** The text is saved nowhere yet (sending was undone or failed): keep it even if untouched. */
    unsaved?: boolean
    /** Which editor this is, handed back with `onkept`. */
    session?: number
    accounts: AccountInfo[]
    /** Resolves when queued; rejects with a message to show. */
    onsend: (draft: Draft, draftId: number | null) => Promise<void>
    onclose: () => void
    /** The editor went away and its text was kept as a draft. */
    onkept?: (session: number, draft: Draft, draftId: Promise<number | null>) => void
  } = $props()

  /** How long typing has to pause before the text is saved locally. */
  const AUTOSAVE_MS = 1500
  /** Many servers stop at 25 MB, counted after encoding, which adds a third. */
  const LARGE = 18 * 1024 * 1024

  // The composer works on its own copy; `initial` only seeds it.
  // svelte-ignore state_referenced_locally
  let accountId = $state(initial.account_id || accounts[0]?.id || 0)
  // svelte-ignore state_referenced_locally
  let to = $state(formatRecipients(initial.to))
  // svelte-ignore state_referenced_locally
  let cc = $state(formatRecipients(initial.cc))
  // svelte-ignore state_referenced_locally
  let bcc = $state(formatRecipients(initial.bcc))
  // svelte-ignore state_referenced_locally
  let showCopies = $state(initial.cc.length > 0 || initial.bcc.length > 0)
  // svelte-ignore state_referenced_locally
  let subject = $state(initial.subject)
  // svelte-ignore state_referenced_locally
  let body = $state(initial.body)
  // svelte-ignore state_referenced_locally
  let attachments = $state<DraftFile[]>([...initial.attachments])
  const totalSize = $derived(attachments.reduce((sum, f) => sum + f.size, 0))
  /** Files being copied into the store right now. */
  let adding = $state(0)
  let added: Promise<unknown> = Promise.resolve()
  let dragOver = $state(false)
  let known = $state<Recipient[]>([])
  let error = $state('')
  let sending = $state(false)
  let confirmDiscard = $state(false)
  let confirmNoSubject = $state(false)
  let savedId: number | null = null
  // svelte-ignore state_referenced_locally
  const mySession = session
  /** Sent or thrown away: nothing is kept when the editor goes. */
  let finished = false
  let autosaveTimer: ReturnType<typeof setTimeout> | undefined
  /** Saves run one after another, so a late one cannot undo a newer one. */
  // svelte-ignore state_referenced_locally
  let saving: Promise<void> = Promise.resolve(draftId).then((id) => {
    savedId ??= id ?? null
  })
  let toInput: HTMLInputElement | undefined = $state()
  let fileInput: HTMLInputElement | undefined = $state()
  let bodyInput: HTMLTextAreaElement | undefined = $state()

  // svelte-ignore state_referenced_locally
  const original = JSON.stringify([to, cc, bcc, subject, body, initial.attachments.map((f) => f.id)])
  // svelte-ignore state_referenced_locally
  const onlyHere = unsaved
  // svelte-ignore state_referenced_locally
  const startedFrom = draftId
  const dirty = $derived(onlyHere || JSON.stringify([to, cc, bcc, subject, body, attachments.map((f) => f.id)]) !== original)
  /** Autosaved since the editor opened; the saved text may differ from the one shown. */
  let autosaved = false

  function draft(): Draft | string {
    const parsed = [to, cc, bcc].map(parseRecipients)
    const bad = parsed.flatMap((p) => p.invalid)
    if (bad.length) return `Ungültige Adresse: ${bad.join(', ')}`
    const [t, c, b] = parsed.map((p) => p.recipients)
    if (t.length + c.length + b.length === 0) return 'Bitte mindestens einen Empfänger angeben.'
    return { ...initial, account_id: accountId, to: t, cc: c, bcc: b, subject, body, attachments: $state.snapshot(attachments) }
  }

  /**
   * The editor's state for saving, without checks: half-typed addresses are
   * kept as they are, so nothing the user wrote gets lost.
   */
  function snapshot(): Draft {
    const keep = (input: string): Recipient[] => {
      const parsed = parseRecipients(input)
      return [...parsed.recipients, ...parsed.invalid.map((address) => ({ name: null, address }))]
    }
    return { ...initial, account_id: accountId, to: keep(to), cc: keep(cc), bcc: keep(bcc), subject, body, attachments: $state.snapshot(attachments) }
  }

  function save(leave: boolean) {
    clearTimeout(autosaveTimer)
    saveAs(snapshot(), leave)
  }

  function saveAs(d: Draft, leave: boolean) {
    saving = saving.then(async () => {
      if (leave) {
        // A file still being copied belongs to the draft too.
        await added
        d.attachments = $state.snapshot(attachments)
      }
      try {
        savedId = await api.saveDraft(savedId, d, leave)
      } catch (e) {
        // Shown, but never in the way of writing on.
        error = `Entwurf nicht gespeichert: ${e}`
      }
    })
  }

  // Saves locally a moment after typing stops.
  $effect(() => {
    void [to, cc, bcc, subject, body, accountId, attachments.length]
    if (!dirty) return
    clearTimeout(autosaveTimer)
    autosaveTimer = setTimeout(() => {
      autosaved = true
      save(false)
    }, AUTOSAVE_MS)
    return () => clearTimeout(autosaveTimer)
  })

  // Closing or replacing the editor keeps the text: the draft is saved and
  // copied to the drafts folder in the background.
  onDestroy(() => {
    clearTimeout(autosaveTimer)
    if (finished) return
    if (!dirty) {
      // Back to how it was. Autosave may have kept something in between:
      // restore the saved draft, or drop the one it created.
      if (autosaved && startedFrom !== null) save(true)
      else if (autosaved) {
        void saving.then(async () => {
          if (savedId !== null) await api.discardDraft(savedId)
        })
      }
      return
    }
    const d = snapshot()
    saveAs(d, true)
    onkept?.(mySession, d, saving.then(() => savedId))
  })

  async function send(withoutSubject = false) {
    if (sending) return
    if (adding) {
      error = 'Einen Moment noch, die Anhänge werden gerade übernommen.'
      return
    }
    const d = draft()
    if (typeof d === 'string') {
      error = d
      return
    }
    if (!d.subject.trim() && !withoutSubject) {
      confirmNoSubject = true
      return
    }
    confirmNoSubject = false
    sending = true
    error = ''
    clearTimeout(autosaveTimer)
    await saving
    try {
      finished = true
      await onsend(d, savedId)
    } catch (e) {
      finished = false
      error = String(e)
      sending = false
    }
  }

  function add(work: Promise<DraftFile[]>) {
    adding++
    error = ''
    const done = work
      .then((files) => {
        attachments.push(...files)
      })
      .catch((e) => {
        error = `Nicht angehängt: ${e}`
      })
      .finally(() => {
        adding--
      })
    added = Promise.all([added, done])
  }

  function addFiles(list: FileList | null | undefined) {
    // One by one: several large files at once would fill the memory, and one
    // that fails must not cost the others.
    for (const file of list ?? []) {
      const before = added
      add(before.then(async () => [await api.attachFile(file)]))
    }
  }

  function onPaste(e: ClipboardEvent) {
    const files = e.clipboardData?.files
    // Text copied from an office program often comes with a picture of itself.
    if (!files?.length || e.clipboardData?.types.includes('text/plain')) return
    e.preventDefault()
    addFiles(files)
  }

  function onDrag(phase: 'over' | 'gone' | 'dropped') {
    dragOver = phase === 'over'
    if (phase === 'dropped') add(api.attachDropped())
  }

  function close() {
    onclose()
  }

  async function discard() {
    if ((dirty || savedId !== null) && !confirmDiscard) {
      confirmDiscard = true
      return
    }
    finished = true
    clearTimeout(autosaveTimer)
    await saving
    if (savedId !== null) {
      try {
        await api.discardDraft(savedId)
      } catch {
        // The draft stays listed; the user can throw it away again.
      }
    }
    onclose()
  }

  function onKeydown(e: KeyboardEvent) {
    if ((e.ctrlKey || e.metaKey) && e.key === 'Enter') {
      e.preventDefault()
      send()
    } else if (e.key === 'Escape') {
      e.preventDefault()
      e.stopPropagation()
      close()
    }
  }

  onMount(() => {
    let gone = false
    let stopDrag: (() => void) | undefined
    void api.onFileDrag(onDrag).then((stop) => {
      if (gone) stop()
      else stopDrag = stop
    })
    // Without suggestions addresses can still be typed.
    api.knownAddresses().then(
      (list) => (known = list),
      () => {},
    )
    // Replies start in the text (above the quote), new mails in "An".
    if (initial.to.length && bodyInput) {
      bodyInput.focus()
      bodyInput.setSelectionRange(0, 0)
      bodyInput.scrollTop = 0
    } else {
      toInput?.focus()
    }
    return () => {
      gone = true
      stopDrag?.()
    }
  })
</script>

<!-- svelte-ignore a11y_no_noninteractive_element_interactions -->
<div
  class="composer"
  role="dialog"
  tabindex="-1"
  aria-label={subject ? `Verfassen: ${subject}` : 'Neue Nachricht'}
  onkeydown={onKeydown}
  onpaste={onPaste}
>
  <header>
    <h2>{subject.trim() || 'Neue Nachricht'}</h2>
    <button type="button" class="icon-btn" onclick={close} aria-label="Schließen">
      <Icon name="x" size={18} />
    </button>
  </header>

  <div class="fields">
    {#if accounts.length > 1}
      <label class="row">
        <span>Von</span>
        <select bind:value={accountId}>
          {#each accounts as a (a.id)}
            <option value={a.id}>{a.display_name ? `${a.display_name} <${a.email}>` : a.email}</option>
          {/each}
        </select>
      </label>
    {/if}
    <div class="row">
      <label for="composer-to">An</label>
      <RecipientInput id="composer-to" bind:value={to} bind:input={toInput} {known} />
      {#if !showCopies}
        <button type="button" class="link-btn" onclick={() => (showCopies = true)}>Kopie</button>
      {/if}
    </div>
    {#if showCopies}
      <div class="row">
        <label for="composer-cc">Kopie</label>
        <RecipientInput id="composer-cc" bind:value={cc} {known} />
      </div>
      <div class="row">
        <label for="composer-bcc" title="Blindkopie: für die anderen Empfänger unsichtbar">Blind</label>
        <RecipientInput id="composer-bcc" bind:value={bcc} {known} />
      </div>
    {/if}
    <label class="row">
      <span>Betreff</span>
      <input bind:value={subject} type="text" />
    </label>
  </div>

  <textarea bind:this={bodyInput} bind:value={body} aria-label="Nachricht"></textarea>

  {#if attachments.length || adding}
    <ul class="files" aria-label="Anhänge">
      {#each attachments as file (file.id)}
        <li>
          <Icon name="paperclip" size={14} />
          <span class="file-name" title={file.name}>{file.name}</span>
          <span class="file-size">{formatSize(file.size)}</span>
          <button
            type="button"
            class="icon-btn"
            aria-label="{file.name} entfernen"
            title="Entfernen"
            onclick={() => (attachments = attachments.filter((f) => f.id !== file.id))}
          >
            <Icon name="x" size={14} />
          </button>
        </li>
      {/each}
      {#if adding}<li class="file-size" role="status">Wird angehängt …</li>{/if}
    </ul>
    {#if totalSize > LARGE}
      <p class="large" role="status">
        Zusammen {formatSize(totalSize)}. Viele Anbieter nehmen Mails nur bis etwa 25 MB an.
      </p>
    {/if}
  {/if}
  {#if dragOver}
    <div class="drop" aria-hidden="true"><Icon name="paperclip" size={28} /> Zum Anhängen loslassen</div>
  {/if}

  {#if error}<div class="error" role="alert">{error}</div>{/if}

  <footer>
    {#if confirmDiscard}
      <span class="discard-q">Entwurf verwerfen?</span>
      <button type="button" class="btn" onclick={() => (confirmDiscard = false)}>Weiter schreiben</button>
      <button type="button" class="btn danger" onclick={discard}>Verwerfen</button>
    {:else if confirmNoSubject}
      <span class="discard-q">Ohne Betreff senden?</span>
      <button type="button" class="btn" onclick={() => (confirmNoSubject = false)}>Betreff ergänzen</button>
      <button type="button" class="btn primary" onclick={() => send(true)}>Trotzdem senden</button>
    {:else}
      <span class="hint"><kbd>Strg</kbd>+<kbd>Enter</kbd> sendet · Schließen behält den Entwurf</span>
      <input
        bind:this={fileInput}
        type="file"
        multiple
        hidden
        onchange={(e) => {
          addFiles(e.currentTarget.files)
          // So the same file can be chosen again after removing it.
          e.currentTarget.value = ''
        }}
      />
      <button type="button" class="btn" onclick={() => fileInput?.click()}>
        <Icon name="paperclip" size={16} />
        Anhängen
      </button>
      <button type="button" class="btn" onclick={discard}>Verwerfen</button>
      <button type="button" class="btn primary" onclick={() => send()} disabled={sending}>
        <Icon name="send" size={16} />
        {sending ? 'Wird gesendet …' : 'Senden'}
      </button>
    {/if}
  </footer>
</div>

<style>
  .composer {
    position: absolute;
    inset: 0;
    z-index: 5;
    display: flex;
    flex-direction: column;
    background: var(--surface-raised);
    border-left: 1px solid var(--border);
  }
  header {
    display: flex;
    align-items: center;
    gap: 8px;
    padding: 14px 18px 8px;
  }
  h2 {
    flex: 1;
    margin: 0;
    font-size: 17px;
    font-weight: 650;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .icon-btn {
    border: 0;
    background: none;
    color: var(--text-muted);
    padding: 4px;
    border-radius: 6px;
  }
  .icon-btn:hover {
    background: var(--hover);
  }
  .fields {
    padding: 0 18px;
  }
  .row {
    display: flex;
    align-items: center;
    gap: 10px;
    border-bottom: 1px solid var(--border);
    padding: 6px 0;
  }
  .row span,
  .row label {
    width: 56px;
    flex: none;
    color: var(--text-muted);
    font-size: 13px;
  }
  .row input,
  .row select {
    flex: 1;
    min-width: 0;
    border: 0;
    outline: 0;
    background: none;
    padding: 4px 0;
    color: var(--text);
  }
  .row select {
    background: var(--surface-raised);
  }
  .row:focus-within {
    border-bottom-color: var(--highlight);
  }
  .link-btn {
    border: 0;
    background: none;
    color: var(--accent-text);
    font-size: 13px;
    font-weight: 600;
  }
  textarea {
    flex: 1;
    margin: 10px 18px 0;
    padding: 10px 12px;
    border: 1px solid var(--border);
    border-radius: var(--radius);
    background: var(--bg);
    color: var(--text);
    font: 14px/1.55 var(--font);
    resize: none;
    outline: none;
  }
  textarea:focus {
    border-color: var(--highlight);
  }
  .files {
    list-style: none;
    display: flex;
    flex-wrap: wrap;
    gap: 6px;
    margin: 8px 18px 0;
    padding: 0;
    /* Many files scroll here instead of pushing the text away. */
    max-height: 104px;
    overflow-y: auto;
    flex: none;
  }
  .files li {
    display: flex;
    align-items: center;
    gap: 6px;
    max-width: 100%;
    padding: 3px 4px 3px 8px;
    border: 1px solid var(--border);
    border-radius: var(--radius);
    background: var(--surface);
    font-size: 13px;
  }
  .files :global(svg) {
    flex: none;
  }
  .file-name {
    font-weight: 600;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
    max-width: 280px;
  }
  .file-size {
    color: var(--text-muted);
    white-space: nowrap;
  }
  .large {
    margin: 6px 18px 0;
    font-size: 13px;
    color: var(--text-muted);
  }
  .drop {
    position: absolute;
    inset: 8px;
    z-index: 20;
    display: flex;
    align-items: center;
    justify-content: center;
    gap: 10px;
    font-size: 17px;
    font-weight: 600;
    border: 2px dashed var(--highlight);
    border-radius: var(--radius);
    background: color-mix(in srgb, var(--surface-raised) 90%, transparent);
    pointer-events: none;
  }
  .error {
    margin: 8px 18px 0;
    padding: 6px 10px;
    border-radius: var(--radius);
    border: 1px solid color-mix(in srgb, var(--danger) 50%, transparent);
    background: color-mix(in srgb, var(--danger) 10%, transparent);
    font-size: 13px;
  }
  footer {
    display: flex;
    align-items: center;
    gap: 8px;
    justify-content: flex-end;
    padding: 12px 18px 16px;
  }
  .hint,
  .discard-q {
    margin-right: auto;
    font-size: 12px;
    color: var(--text-muted);
  }
  .discard-q {
    font-size: 13px;
    color: var(--text);
    font-weight: 600;
  }
  kbd {
    font-family: inherit;
    font-size: 11px;
    padding: 0 4px;
    border: 1px solid var(--border);
    border-radius: 4px;
  }
  .btn {
    display: inline-flex;
    align-items: center;
    gap: 6px;
    padding: 6px 14px;
    border-radius: var(--radius);
    border: 1px solid var(--border);
    background: var(--surface);
    font-weight: 600;
  }
  .btn:hover:not(:disabled) {
    background: var(--hover);
  }
  .btn.primary {
    background: var(--accent-fill);
    color: var(--on-accent-fill);
    border-color: transparent;
  }
  .btn.primary:hover:not(:disabled) {
    filter: brightness(1.08);
    background: var(--accent-fill);
  }
  .btn.danger {
    background: var(--danger);
    color: #ffffff;
    border-color: transparent;
  }
  .btn:disabled {
    opacity: 0.7;
    cursor: progress;
  }
</style>
