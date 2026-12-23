<!-- Shown only while mail is still leaving when the user closes Halcyon. -->
<script lang="ts">
  import Modal from './Modal.svelte'
  import type { OutboxEntry } from './types'

  let {
    waiting,
    stuck,
    onstay,
    onleave,
  }: { waiting: number; stuck: OutboxEntry[]; onstay: () => void; onleave: () => void } = $props()
</script>

<Modal
  title={stuck.length ? 'Noch nicht gesendet' : 'Wird noch gesendet …'}
  role="alertdialog"
  onclose={onstay}
>
  {#if stuck.length}
    {#each stuck as o (o.id)}
      <p>
        „{o.subject || '(kein Betreff)'}“ konnte nicht gesendet werden{o.last_error ? `: ${o.last_error}` : ''}.
        {#if o.state === 'queued'}Halcyon versucht es wieder, sobald es das nächste Mal läuft.{:else}Die Mail bleibt im Postausgang.{/if}
      </p>
    {/each}
  {:else}
    <p>
      {waiting === 1 ? 'Eine Mail ist' : `${waiting} Mails sind`} noch unterwegs. Halcyon schließt danach von selbst.
    </p>
  {/if}
  <div class="actions">
    <button type="button" class="btn" onclick={onleave}>Trotzdem schließen</button>
    <button type="button" class="btn" onclick={onstay}>Offen lassen</button>
  </div>
</Modal>
