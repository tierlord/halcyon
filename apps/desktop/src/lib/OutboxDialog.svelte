<!-- Mail that has not left yet, with the reason and what can be done. -->
<script lang="ts">
  import { accountLabel } from './format'
  import Modal from './Modal.svelte'
  import type { AccountInfo, OutboxEntry } from './types'

  let {
    entries,
    accounts,
    onclose,
    onedit,
    onretry,
    ondiscard,
  }: {
    entries: OutboxEntry[]
    accounts: AccountInfo[]
    onclose: () => void
    onedit: (id: number) => Promise<void>
    onretry: (id: number) => Promise<void>
    ondiscard: (id: number) => Promise<void>
  } = $props()

  let confirming = $state<number | null>(null)
  let error = $state('')

  const delivered = (o: OutboxEntry) => o.state === 'copy_due' || o.state === 'copying'
  const busy = (o: OutboxEntry) => o.state === 'sending' || o.state === 'copying'

  function status(o: OutboxEntry): string {
    if (o.state === 'failed') return 'Nicht gesendet'
    if (o.state === 'sending') return 'Wird gerade gesendet …'
    if (delivered(o)) return 'Gesendet. Die Kopie unter „Gesendet“ folgt noch.'
    if (o.attempts === 0) return 'Wird gleich gesendet'
    const at = new Date(o.send_after * 1000).toLocaleTimeString('de-DE', { hour: '2-digit', minute: '2-digit' })
    return `Noch nicht gesendet. Nächster Versuch um ${at} Uhr oder sobald das Netz wieder da ist.`
  }

  async function run(action: (id: number) => Promise<void>, id: number) {
    confirming = null
    error = ''
    try {
      await action(id)
    } catch (e) {
      error = String(e)
    }
  }
</script>

<Modal title="Postausgang" {onclose}>
  {#if error}<p class="problem" role="alert">{error}</p>{/if}
  {#if entries.length === 0}
    <p>Der Postausgang ist leer. Alle Mails sind verschickt.</p>
  {/if}
  <ul>
    {#each entries as o (o.id)}
      {@const account = accounts.find((a) => a.id === o.account_id)}
      <li>
        <strong>{o.subject || '(kein Betreff)'}</strong>
        <span class="muted">
          An {o.recipients.join(', ')}{#if account && accounts.length > 1}{' '}· über {accountLabel(account.email)}{/if}
        </span>
        <span class:problem={o.state === 'failed'}>{status(o)}</span>
        {#if o.last_error}<span class="muted reason">{o.last_error}</span>{/if}
        {#if !busy(o)}
          <div class="actions">
            {#if confirming === o.id}
              <span class="ask">{delivered(o) ? 'Auf die Kopie verzichten?' : 'Mail endgültig verwerfen?'}</span>
              <button type="button" class="btn" onclick={() => (confirming = null)}>Behalten</button>
              <button type="button" class="btn danger" onclick={() => run(ondiscard, o.id)}>Verwerfen</button>
            {:else}
              <button type="button" class="btn" onclick={() => (confirming = o.id)}>Verwerfen</button>
              {#if !delivered(o)}
                <button type="button" class="btn" onclick={() => run(onedit, o.id)}>Bearbeiten</button>
              {/if}
              <button type="button" class="btn" onclick={() => run(onretry, o.id)}>Jetzt versuchen</button>
            {/if}
          </div>
        {/if}
      </li>
    {/each}
  </ul>
</Modal>

<style>
  ul {
    margin: 0;
    padding: 0;
    list-style: none;
  }
  li {
    display: flex;
    flex-direction: column;
    gap: 2px;
    padding: 12px 0;
    border-top: 1px solid var(--border);
    overflow-wrap: anywhere;
  }
  .muted {
    color: var(--text-muted);
  }
  .reason {
    font-size: 12px;
  }
  .problem {
    color: var(--danger);
    font-weight: 600;
  }
  .actions {
    align-items: center;
    margin-top: 8px;
  }
  .ask {
    margin-right: auto;
    font-weight: 600;
  }
</style>
