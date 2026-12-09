<script lang="ts">
  import { onMount } from 'svelte'
  import Icon from './Icon.svelte'
  import { SHORTCUT_GROUPS, setShortcutsEnabled, shortcutsEnabled, staysOn } from './shortcuts.svelte'

  let { onclose }: { onclose: () => void } = $props()

  let dialogEl: HTMLDialogElement | undefined = $state()

  // A native modal dialog: focus stays inside, the rest of the app is inert,
  // Esc closes it, and focus returns to where it was.
  onMount(() => {
    dialogEl?.showModal()
  })

  function onBackdropClick(e: MouseEvent) {
    if (e.target === dialogEl) dialogEl?.close()
  }
</script>

<!-- svelte-ignore a11y_click_events_have_key_events -->
<!-- svelte-ignore a11y_no_noninteractive_element_interactions -->
<dialog
  bind:this={dialogEl}
  class="shortcuts"
  aria-labelledby="shortcuts-title"
  onclose={onclose}
  onclick={onBackdropClick}
>
  <header>
    <h2 id="shortcuts-title">Tastenkürzel</h2>
    <button type="button" class="icon-btn" onclick={() => dialogEl?.close()} aria-label="Schließen">
      <Icon name="x" size={18} />
    </button>
  </header>

  <div class="body">
    <div class="switch-row">
      <div class="switch-text">
        <span class="switch-title" id="shortcuts-switch-label">Einzeltasten-Kürzel</span>
        <span class="switch-hint" id="shortcuts-switch-hint">
          Buchstaben und Zeichen wie <kbd>r</kbd> oder <kbd>/</kbd>. Pfeiltasten, <kbd>Esc</kbd>,
          <kbd>Entf</kbd> und Kürzel mit <kbd>Strg</kbd> gehen immer.
        </span>
      </div>
      <button
        type="button"
        role="switch"
        aria-checked={shortcutsEnabled()}
        aria-labelledby="shortcuts-switch-label"
        aria-describedby="shortcuts-switch-hint"
        class="switch-btn"
        class:on={shortcutsEnabled()}
        onclick={() => setShortcutsEnabled(!shortcutsEnabled())}
      >
        <span class="switch-thumb"></span>
      </button>
    </div>

    {#each SHORTCUT_GROUPS as group (group.title)}
      <section aria-labelledby="sc-{group.title}">
        <h3 id="sc-{group.title}">{group.title}</h3>
        <dl>
          {#each group.items as item (item.label)}
            {@const usable = item.keys.filter((c) => shortcutsEnabled() || staysOn(c))}
            <div class="row" class:off={usable.length === 0}>
              <dt>{item.label}</dt>
              <dd>
                {#if usable.length === 0}
                  <span class="sr-only">abgeschaltet:</span>
                {/if}
                {#each item.keys as combo, i (i)}
                  {@const live = shortcutsEnabled() || staysOn(combo)}
                  {#if i > 0}<span class="or">oder</span>{/if}
                  <span class="combo" class:dead={!live}>
                    {#each combo as key, j (j)}
                      {#if j > 0}+{/if}<kbd>{key}</kbd>
                    {/each}
                  </span>
                {/each}
              </dd>
            </div>
          {/each}
        </dl>
      </section>
    {/each}
  </div>
</dialog>

<style>
  .shortcuts {
    width: min(520px, calc(100% - 40px));
    max-height: min(86vh, 720px);
    padding: 0;
    border: 1px solid var(--border);
    border-radius: calc(var(--radius) + 4px);
    background: var(--surface-raised);
    color: var(--text);
    box-shadow: 0 18px 48px color-mix(in srgb, var(--pitch-black) 35%, transparent);
    overflow: hidden;
  }
  .shortcuts[open] {
    display: flex;
    flex-direction: column;
  }
  .shortcuts::backdrop {
    background: color-mix(in srgb, var(--pitch-black) 55%, transparent);
  }
  header {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    padding: 14px 18px;
    border-bottom: 1px solid var(--border);
    background: var(--surface);
  }
  h2 {
    margin: 0;
    font-size: 16px;
    font-weight: 650;
  }
  .icon-btn {
    display: inline-flex;
    padding: 6px;
    border: 0;
    border-radius: var(--radius);
    background: none;
    color: var(--text-muted);
  }
  .icon-btn:hover {
    background: var(--hover);
    color: var(--text);
  }
  .body {
    padding: 16px 18px 20px;
    overflow-y: auto;
    display: flex;
    flex-direction: column;
    gap: 18px;
  }
  .switch-row {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 16px;
    padding-bottom: 16px;
    border-bottom: 1px solid var(--border);
  }
  .switch-text {
    display: flex;
    flex-direction: column;
    gap: 3px;
  }
  .switch-title {
    font-size: 14px;
    font-weight: 600;
  }
  .switch-hint {
    font-size: 12px;
    line-height: 1.5;
    color: var(--text-muted);
  }
  .switch-btn {
    flex: none;
    position: relative;
    width: 34px;
    height: 20px;
    padding: 0;
    border: 0;
    border-radius: 99px;
    background: color-mix(in srgb, var(--text) 22%, transparent);
    transition: background-color 0.16s ease;
  }
  .switch-btn.on {
    background: var(--accent-fill);
  }
  .switch-thumb {
    position: absolute;
    top: 2px;
    left: 2px;
    width: 16px;
    height: 16px;
    border-radius: 50%;
    background: #ffffff;
    transition: transform 0.16s ease;
  }
  .switch-btn.on .switch-thumb {
    transform: translateX(14px);
  }
  h3 {
    margin: 0 0 6px;
    font-size: 11px;
    font-weight: 650;
    text-transform: uppercase;
    letter-spacing: 0.06em;
    color: var(--text-muted);
  }
  dl {
    margin: 0;
  }
  .row {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    padding: 5px 0;
    font-size: 13px;
  }
  .row.off dt {
    color: var(--text-muted);
  }
  dd {
    margin: 0;
    display: flex;
    align-items: center;
    gap: 6px;
    flex: none;
  }
  .or {
    font-size: 11px;
    color: var(--text-muted);
  }
  .combo {
    display: inline-flex;
    align-items: center;
    gap: 3px;
    font-size: 11px;
    color: var(--text-muted);
  }
  .combo.dead {
    opacity: 0.45;
    text-decoration: line-through;
  }
  kbd {
    display: inline-block;
    min-width: 20px;
    padding: 1px 6px;
    border: 1px solid var(--border);
    border-bottom-width: 2px;
    border-radius: 5px;
    background: var(--surface);
    font: 12px/1.5 var(--font);
    text-align: center;
    color: var(--text);
  }
  .switch-hint kbd {
    min-width: 0;
    padding: 0 4px;
    font-size: 11px;
  }
  @media (prefers-reduced-motion: reduce) {
    .switch-btn,
    .switch-thumb {
      transition: none;
    }
  }
</style>
