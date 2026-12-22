<script lang="ts">
  import { onDestroy, onMount } from 'svelte'
  import * as api from './api'
  import Icon from './Icon.svelte'
  import { formatRecipients, parseRecipients } from './recipients'
  import type { AccountInfo, Draft, Recipient } from './types'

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
  let bodyInput: HTMLTextAreaElement | undefined = $state()

  // svelte-ignore state_referenced_locally
  const original = JSON.stringify([to, cc, bcc, subject, body])
  // svelte-ignore state_referenced_locally
  const onlyHere = unsaved
  // svelte-ignore state_referenced_locally
  const startedFrom = draftId
  const dirty = $derived(onlyHere || JSON.stringify([to, cc, bcc, subject, body]) !== original)
  /** Autosaved since the editor opened; the saved text may differ from the one shown. */
  let autosaved = false

  function draft(): Draft | string {
    const parsed = [to, cc, bcc].map(parseRecipients)
    const bad = parsed.flatMap((p) => p.invalid)
    if (bad.length) return `Ungültige Adresse: ${bad.join(', ')}`
    const [t, c, b] = parsed.map((p) => p.recipients)
    if (t.length + c.length + b.length === 0) return 'Bitte mindestens einen Empfänger angeben.'
    return { ...initial, account_id: accountId, to: t, cc: c, bcc: b, subject, body }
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
    return { ...initial, account_id: accountId, to: keep(to), cc: keep(cc), bcc: keep(bcc), subject, body }
  }

  function save(leave: boolean) {
    clearTimeout(autosaveTimer)
    const d = snapshot()
    saving = saving.then(async () => {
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
    void [to, cc, bcc, subject, body, accountId]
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
    save(true)
    onkept?.(mySession, d, saving.then(() => savedId))
  })

  async function send(withoutSubject = false) {
    if (sending) return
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
    // Replies start in the text (above the quote), new mails in "An".
    if (initial.to.length && bodyInput) {
      bodyInput.focus()
      bodyInput.setSelectionRange(0, 0)
      bodyInput.scrollTop = 0
    } else {
      toInput?.focus()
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
    <label class="row">
      <span>An</span>
      <input bind:this={toInput} bind:value={to} type="text" spellcheck="false" autocomplete="off" />
      {#if !showCopies}
        <button type="button" class="link-btn" onclick={() => (showCopies = true)}>Kopie</button>
      {/if}
    </label>
    {#if showCopies}
      <label class="row">
        <span>Kopie</span>
        <input bind:value={cc} type="text" spellcheck="false" autocomplete="off" />
      </label>
      <label class="row">
        <span title="Blindkopie: für die anderen Empfänger unsichtbar">Blind</span>
        <input bind:value={bcc} type="text" spellcheck="false" autocomplete="off" />
      </label>
    {/if}
    <label class="row">
      <span>Betreff</span>
      <input bind:value={subject} type="text" />
    </label>
  </div>

  <textarea bind:this={bodyInput} bind:value={body} aria-label="Nachricht"></textarea>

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
  .row span {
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
