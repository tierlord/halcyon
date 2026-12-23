<!-- Backups, the recovery key and the log file. -->
<script lang="ts">
  import { onMount } from 'svelte'
  import * as api from './api'
  import Modal from './Modal.svelte'
  import type { BackupInfo } from './types'

  let { onclose }: { onclose: () => void } = $props()

  let backups = $state<BackupInfo[] | null>(null)
  let key = $state('')
  let busy = $state(false)
  let error = $state('')

  const when = (t: number) =>
    new Date(t * 1000).toLocaleString('de-DE', { dateStyle: 'medium', timeStyle: 'short' })

  async function load() {
    backups = (await api.safetyInfo()).backups
  }

  async function run(action: () => Promise<unknown>) {
    error = ''
    try {
      await action()
    } catch (e) {
      error = String(e)
    }
  }

  async function backUp() {
    busy = true
    await run(async () => {
      await api.backUpNow()
      await load()
    })
    busy = false
  }

  onMount(() => void run(load))
</script>

<Modal title="Sicherung und Protokoll" {onclose}>
  {#if error}<p class="problem" role="alert">{error}</p>{/if}

  <h3>Sicherung</h3>
  <p>
    Halcyon sichert einmal am Tag, was nur auf diesem Rechner liegt: Zuordnungen, Gelerntes, Belege, Entwürfe und den
    Postausgang. Die Mails selbst liegen auf dem Server.
  </p>
  <p aria-live="polite">
    {#if backups === null}&nbsp;{:else if backups.length}Letzte Sicherung: <strong>{when(backups[0].created_at)}</strong>{:else}Es gibt noch keine Sicherung.{/if}
  </p>
  <div class="actions">
    {#if backups?.length}
      <button type="button" class="btn" onclick={() => run(() => api.showFolder('backups'))}>Ordner öffnen</button>
    {/if}
    <button type="button" class="btn" onclick={backUp} disabled={busy}>{busy ? 'Sichert …' : 'Jetzt sichern'}</button>
  </div>

  <h3>Wiederherstellungsschlüssel</h3>
  <p>
    Datenbank und Sicherungen sind verschlüsselt. Der Schlüssel liegt im Schlüsselbund dieses Rechners. Bewahre ihn
    zusätzlich an einem sicheren Ort auf, zum Beispiel in deinem Passwortmanager. Wer ihn und die Dateien hat, kann alles
    lesen.
  </p>
  {#if key}
    <code class="key">{key}</code>
  {:else}
    <div class="actions">
      <button type="button" class="btn" onclick={() => run(async () => (key = await api.recoveryKey()))}>
        Schlüssel anzeigen
      </button>
    </div>
  {/if}

  <h3>Protokoll</h3>
  <p>Falls etwas schiefgeht: Hier steht, was Halcyon getan hat. Mailtexte stehen nicht darin.</p>
  <div class="actions">
    <button type="button" class="btn" onclick={() => run(() => api.showFolder('log'))}>Protokoll öffnen</button>
  </div>
</Modal>

<style>
  h3 {
    margin: 18px 0 4px;
    font-size: 13px;
  }
  .problem {
    color: var(--danger);
    font-weight: 600;
  }
  .key {
    display: block;
    padding: 10px 12px;
    border-radius: var(--radius);
    background: var(--surface);
    font-size: 13px;
    line-height: 1.7;
    user-select: all;
  }
</style>
