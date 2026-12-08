<script lang="ts">
  let { failure }: { failure: { error: string; path: string } } = $props()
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
    Häufige Ursachen: Der Ordner ist schreibgeschützt, die Festplatte ist voll, oder eine zweite
    Halcyon-Instanz hält die Datei. Einen anderen Ort kannst du mit der Umgebungsvariable
    <code>HALCYON_DB</code> wählen. Danach Halcyon neu starten.
  </p>
</main>

<style>
  .startup-error {
    max-width: 560px;
    margin: 12vh auto 0;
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
  .hint {
    color: var(--text-muted);
  }
</style>
