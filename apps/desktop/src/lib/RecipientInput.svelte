<script lang="ts">
  // An address field with suggestions. It stays plain text (several addresses
  // separated by commas); the suggestions concern the entry at the caret.
  import { tick } from 'svelte'
  import { entryAt, formatRecipients, matchRecipients, parseRecipients } from './recipients'
  import type { Recipient } from './types'

  let {
    id,
    value = $bindable(),
    known,
    input = $bindable(),
  }: {
    id: string
    value: string
    known: Recipient[]
    input?: HTMLInputElement
  } = $props()

  let suggestions = $state<Recipient[]>([])
  let active = $state(0)
  const open = $derived(suggestions.length > 0)

  function suggest() {
    const entry = entryAt(value, input?.selectionStart ?? value.length)
    const taken = new Set(parseRecipients(value).recipients.map((r) => r.address))
    suggestions = matchRecipients(known, entry.text, taken)
    // A finished address stands: Enter and Tab must not replace it.
    active = parseRecipients(entry.text).recipients.length ? -1 : 0
  }

  function close() {
    suggestions = []
  }

  async function accept(r: Recipient) {
    const entry = entryAt(value, input?.selectionStart ?? value.length)
    const before = value.slice(0, entry.start) + formatRecipients([r])
    const after = value.slice(entry.end)
    // At the end the next address can follow right away.
    const text = after.trim() ? before : `${before}, `
    value = after.trim() ? text + after : text
    close()
    await tick()
    input?.focus()
    input?.setSelectionRange(text.length, text.length)
  }

  function onKeydown(e: KeyboardEvent) {
    if (!open || e.isComposing || e.ctrlKey || e.metaKey || e.altKey) return
    const n = suggestions.length
    if (e.key === 'ArrowDown') active = (active + 1) % n
    else if (e.key === 'ArrowUp') active = active <= 0 ? n - 1 : active - 1
    else if ((e.key === 'Enter' || (e.key === 'Tab' && !e.shiftKey)) && active >= 0) {
      void accept(suggestions[active])
    } else if (e.key === 'Escape') {
      close()
      // Only the list closes, not the editor.
      e.stopPropagation()
    } else return
    e.preventDefault()
  }
</script>

<div class="wrap">
  <input
    {id}
    bind:this={input}
    bind:value
    type="text"
    spellcheck="false"
    autocomplete="off"
    role="combobox"
    aria-autocomplete="list"
    aria-expanded={open}
    aria-controls="{id}-list"
    aria-activedescendant={open && active >= 0 ? `${id}-${active}` : undefined}
    oninput={suggest}
    onkeydown={onKeydown}
    onblur={close}
  />
  <ul id="{id}-list" role="listbox" aria-label="Vorschläge" hidden={!open}>
    {#each suggestions as r, i (r.address)}
      <!-- The keyboard works through the field; mousedown keeps the focus there. -->
      <!-- svelte-ignore a11y_click_events_have_key_events -->
      <li
        id="{id}-{i}"
        role="option"
        aria-selected={i === active}
        onmousedown={(e) => e.preventDefault()}
        onclick={() => accept(r)}
      >
        {#if r.name}<span class="name">{r.name}</span>{/if}
        <span class="address">{r.address}</span>
      </li>
    {/each}
  </ul>
</div>

<style>
  .wrap {
    position: relative;
    flex: 1;
    min-width: 0;
  }
  input {
    width: 100%;
    border: 0;
    outline: 0;
    background: none;
    padding: 4px 0;
    color: var(--text);
  }
  ul {
    position: absolute;
    z-index: 10;
    top: calc(100% + 6px);
    left: -10px;
    min-width: min(320px, 100%);
    max-width: 100%;
    margin: 0;
    padding: 4px;
    list-style: none;
    background: var(--surface-raised);
    border: 1px solid var(--border);
    border-radius: var(--radius);
    box-shadow: 0 8px 24px rgb(0 0 0 / 0.18);
  }
  li {
    display: flex;
    gap: 8px;
    align-items: baseline;
    padding: 6px 8px;
    border-radius: 6px;
    cursor: pointer;
    white-space: nowrap;
  }
  li:hover,
  li[aria-selected='true'] {
    background: var(--hover);
  }
  .name {
    font-weight: 600;
    overflow: hidden;
    text-overflow: ellipsis;
  }
  /* The address decides where the mail goes, so it is never cut for the name. */
  .address {
    color: var(--text-muted);
    font-size: 13px;
    flex: none;
    max-width: 100%;
    overflow: hidden;
    text-overflow: ellipsis;
  }
</style>
