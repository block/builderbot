<!--
  ParallelSessionSwitch.svelte — the composer's "Run in parallel" switch

  Asks for a commit session in the independent mode: implemented in a private
  worktree beside the branch's other work, then landed through the branch's
  queue. Where the mode is not available the switch is disabled and says why
  in place of its hint (see parallelSession.ts).

  Props:
    checked           — whether the mode is asked for (bindable)
    unavailableReason — why the mode cannot be used here, or null when it can
    disabled          — the composer is busy; the switch is inert but keeps its hint
-->
<script lang="ts">
  import { Switch } from '$lib/components/ui/switch';
  import { PARALLEL_SESSION_HINT } from './parallelSession';

  interface Props {
    checked: boolean;
    unavailableReason?: string | null;
    disabled?: boolean;
  }

  let { checked = $bindable(false), unavailableReason = null, disabled = false }: Props = $props();

  const uid = $props.id();
  const labelId = `${uid}-label`;
  const hintId = `${uid}-hint`;

  let hint = $derived(unavailableReason ?? PARALLEL_SESSION_HINT);
</script>

<div class="parallel-switch" class:unavailable={!!unavailableReason}>
  <!-- An unavailable switch reads as off whatever was asked for: nothing
       it could turn on would be sent. -->
  <Switch
    checked={checked && !unavailableReason}
    onCheckedChange={(next) => (checked = next)}
    disabled={disabled || !!unavailableReason}
    aria-labelledby={labelId}
    aria-describedby={hintId}
  />
  <span id={labelId} class="parallel-switch-label">Run in parallel</span>
  <span id={hintId} class="parallel-switch-hint">{hint}</span>
</div>

<style>
  .parallel-switch {
    display: flex;
    align-items: center;
    flex-wrap: wrap;
    gap: 4px 8px;
    min-width: 0;
    font-size: var(--size-sm);
    line-height: 1.4;
    /* Stays with the actions below it while the editor above takes the
       rest of the dialog. */
    flex-shrink: 0;
  }

  .parallel-switch-label {
    color: var(--text-primary);
    font-weight: 500;
    white-space: nowrap;
  }

  .parallel-switch.unavailable .parallel-switch-label {
    color: var(--text-muted);
  }

  .parallel-switch-hint {
    color: var(--text-muted);
    min-width: 0;
  }
</style>
