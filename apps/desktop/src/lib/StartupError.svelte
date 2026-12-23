<script lang="ts">
  import { onMount } from 'svelte'
  import * as api from './api'
  import type { BackupInfo } from './types'

  let { failure }: { failure: { error: string; path: string } } = $props()

  let backups = $state<BackupInfo[]>([])
  let key = $state('')
  let problem = $state('')
  let busy = $state(false)
  let confirming = $state<BackupInfo | null>(null)

  const when = (t: number) =>
    new Date(t * 1000).toLocaleString('de-DE', { dateStyle: 'medium', timeStyle: 'short' })

  onMount(async () => {
    try {
      backups = (await api.safetyInfo()).backups
    } catch (e) {
      problem = String(e)
    }
  })

  /** Runs a repair and starts Halcyon again if it worked. */
  async function repair(action: () => Promise<void>) {
    busy = true
    problem = ''
    try {
      await action()
      await api.restartApp()
    } catch (e) {
      problem = String(e)
      busy = false
    }
  }
</script>

<main class="startup-error">
  <img src="/halcyon.svg" alt="" width="72" height="72" />
  <h1>Halcyon kann nicht starten</h1>
  <p>
    Die Datenbank mit deinen Mails und Einstellungen lässt sich nicht öffnen. Auf dem Mailserver ist
    nichts verloren; es geht nur um die lokale Kopie.
  </p>
  <dl>
    <dt>Datei</dt>
    <dd><code>{failure.path}</code></dd>
    <dt>Fehler</dt>
    <dd><code>{failure.error}</code></dd>
  </dl>
  <p class="hint">
    Häufige Ursachen: Der Schlüsselbund des Systems ist gesperrt oder läuft nicht (die Datenbank ist
    verschlüsselt, ihr Schlüssel liegt dort), der Ordner ist schreibgeschützt oder die Festplatte ist
    voll. Danach Halcyon neu starten.
  </p>
  <button type="button" disabled={busy} onclick={() => repair(async () => {})}>Neu starten</button>
  {#if problem}<p class="problem" role="alert">{problem}</p>{/if}

  <h2>Schlüssel fehlt im Schlüsselbund?</h2>
  <p>Gib den Wiederherstellungsschlüssel ein, den du dir aufgehoben hast.</p>
  <form
    onsubmit={(e) => {
      e.preventDefault()
      void repair(() => api.adoptRecoveryKey(key))
    }}
  >
    <input bind:value={key} aria-label="Wiederherstellungsschlüssel" autocomplete="off" spellcheck="false" />
    <button type="submit" disabled={busy || !key.trim()}>Übernehmen</button>
  </form>

  {#if backups.length}
    <h2>Datei beschädigt?</h2>
    <p>
      Eine Sicherung bringt Zuordnungen, Gelerntes, Belege und Entwürfe zurück; die Mails lädt Halcyon wieder vom Server.
      Die jetzige Datei bleibt unter einem anderen Namen erhalten.
    </p>
    <ul>
      {#each backups as b (b.name)}
        <li>
          <span>{when(b.created_at)}</span>
          {#if confirming?.name === b.name}
            <button type="button" disabled={busy} onclick={() => repair(() => api.restoreBackup(b.name))}>
              Wirklich einspielen
            </button>
          {:else}
            <button type="button" disabled={busy} onclick={() => (confirming = b)}>Einspielen</button>
          {/if}
        </li>
      {/each}
    </ul>
  {/if}

  <p class="hint">
    Hilft nichts davon, verschiebe die Datei an einen anderen Ort. Dann legt Halcyon eine neue an, und du richtest deine
    Konten neu ein. Einen anderen Speicherort wählst du mit der Umgebungsvariable <code>HALCYON_DB</code>.
  </p>
</main>

<style>
  .startup-error {
    max-width: 560px;
    margin: 8vh auto 48px;
    padding: 0 24px;
    color: var(--text);
  }
  h1 {
    font-size: 24px;
    margin: 16px 0 8px;
  }
  p {
    line-height: 1.5;
  }
  dl {
    display: grid;
    grid-template-columns: max-content 1fr;
    gap: 6px 16px;
    margin: 20px 0;
    padding: 14px 16px;
    border-radius: var(--radius);
    background: var(--surface);
  }
  dt {
    color: var(--text-muted);
  }
  dd {
    margin: 0;
    overflow-wrap: anywhere;
  }
  h2 {
    margin: 28px 0 4px;
    font-size: 16px;
  }
  form {
    display: flex;
    gap: 8px;
  }
  input {
    flex: 1;
    min-width: 0;
    padding: 6px 10px;
    border: 1px solid var(--border);
    border-radius: var(--radius);
    background: var(--surface);
    color: var(--text);
  }
  button {
    padding: 6px 12px;
    border: 1px solid var(--border);
    border-radius: var(--radius);
    background: var(--surface);
    font-weight: 600;
  }
  button:hover:not(:disabled) {
    background: var(--hover);
  }
  ul {
    margin: 0 0 24px;
    padding: 0;
    list-style: none;
  }
  li {
    display: flex;
    align-items: center;
    justify-content: space-between;
    padding: 6px 0;
    border-top: 1px solid var(--border);
  }
  .problem {
    color: var(--danger);
    font-weight: 600;
  }
  .hint {
    color: var(--text-muted);
  }
</style>
