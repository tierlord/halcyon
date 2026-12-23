<!--
  A modal box on the native <dialog>, which keeps the focus inside, closes on
  Escape and gives the focus back afterwards.
-->
<script lang="ts">
  import { onMount, type Snippet } from 'svelte'
  import Icon from './Icon.svelte'

  let {
    title,
    onclose,
    children,
    role = 'dialog',
  }: { title: string; onclose: () => void; children: Snippet; role?: 'dialog' | 'alertdialog' } = $props()

  let dialog: HTMLDialogElement | undefined = $state()
  onMount(() => dialog?.showModal())
</script>

<!-- svelte-ignore a11y_no_noninteractive_element_interactions, a11y_click_events_have_key_events -->
<dialog
  bind:this={dialog}
  {role}
  aria-labelledby="modal-title"
  oncancel={(e) => {
    e.preventDefault()
    onclose()
  }}
  onkeydown={(e) => e.stopPropagation()}
  onclick={(e) => e.target === dialog && onclose()}
>
  <div class="box">
    <header>
      <h2 id="modal-title">{title}</h2>
      <button type="button" class="x" onclick={onclose} aria-label="Schließen"><Icon name="x" size={16} /></button>
    </header>
    {@render children()}
  </div>
</dialog>

<style>
  dialog {
    width: min(560px, calc(100vw - 48px));
    max-height: calc(100vh - 80px);
    padding: 0;
    border: 1px solid var(--border);
    border-radius: 12px;
    background: var(--surface-raised);
    color: var(--text);
    box-shadow: 0 12px 40px color-mix(in srgb, var(--pitch-black) 30%, transparent);
  }
  dialog::backdrop {
    background: color-mix(in srgb, var(--pitch-black) 40%, transparent);
  }
  .box {
    padding: 18px 20px 20px;
    font-size: 13px;
    line-height: 1.5;
  }
  header {
    display: flex;
    align-items: center;
    gap: 12px;
    margin-bottom: 8px;
  }
  h2 {
    flex: 1;
    margin: 0;
    font-size: 16px;
  }
  .x {
    display: grid;
    padding: 4px;
    border: 0;
    border-radius: 6px;
    background: none;
    color: var(--text-muted);
  }
  .x:hover {
    background: var(--hover);
  }
  .box :global(p) {
    margin: 0 0 12px;
  }
  .box :global(.btn) {
    padding: 6px 12px;
    border: 1px solid var(--border);
    border-radius: var(--radius);
    background: var(--surface);
    font-weight: 600;
  }
  .box :global(.btn:hover:not(:disabled)) {
    background: var(--hover);
  }
  .box :global(.btn.danger) {
    border-color: transparent;
    background: var(--danger);
    color: #ffffff;
  }
  .box :global(.actions) {
    display: flex;
    flex-wrap: wrap;
    gap: 8px;
    justify-content: flex-end;
  }
</style>
