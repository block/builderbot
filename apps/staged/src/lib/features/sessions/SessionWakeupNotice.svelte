<!--
  SessionWakeupNotice.svelte — the chat pane's notice for a session that is
  waiting on repo sessions: a project session that ended its turn after
  asking Staged to start a new one when the repo sessions it named have ended.

  The session is still at work through those repo sessions, so the notice
  spins as a live turn's activity row does, and as the session's row in the
  project's notes list does. It is the one place that says what the session
  is waiting on, and when Staged checks in regardless.

  It offers Stop waiting, which removes the wake-up and nothing else: the
  repo sessions keep running and the session stays as its last turn left it.
  The composer is not touched; a message sent while waiting resumes the
  session as usual and leaves the wake-up in place.

  The wake-up names every session it was armed for, including ones that have
  since ended, so the notice counts the ones still in flight itself: from the
  session's in-flight children, read when the wake-up changes and when one of
  the named sessions changes status.
-->
<script lang="ts">
  import LoaderCircle from '@lucide/svelte/icons/loader-circle';
  import * as Alert from '$lib/components/ui/alert';
  import { Button } from '$lib/components/ui/button';
  import { listChildSessions } from '../../commands';
  import { minuteNow } from '../../shared/relativeTime.svelte';
  import { listenToEvent } from '../../transport';
  import type { SessionStatusPayload, SessionWakeup } from '../../types';
  import { liveWakeupTargetCount, STOP_WAITING_TITLE, wakeupNotice } from './sessionWakeup';

  interface Props {
    sessionId: string;
    /** The session's armed wake-up. */
    wakeup: SessionWakeup;
    /** A Stop waiting request is in flight. */
    stopping?: boolean;
    onStopWaiting: () => void;
  }

  let { sessionId, wakeup, stopping = false, onStopWaiting }: Props = $props();

  /** How many of the named sessions are still in flight; unknown until read. */
  let liveTargets = $state<number | undefined>(undefined);
  let countGeneration = 0;

  async function countLiveTargets(id: string, armed: SessionWakeup) {
    const generation = ++countGeneration;
    try {
      const children = await listChildSessions(id);
      // A newer count was asked for; its answer is the current one.
      if (generation !== countGeneration) return;
      liveTargets = liveWakeupTargetCount(
        armed,
        children.map((child) => child.sessionId)
      );
    } catch (e) {
      // The notice falls back to every session named, which is what it
      // showed before the count was known.
      console.error('[SessionWakeupNotice] Failed to load child sessions:', e);
    }
  }

  $effect(() => {
    const id = sessionId;
    const armed = wakeup;
    const targets = new Set(armed.targetSessionIds);
    liveTargets = undefined;
    void countLiveTargets(id, armed);
    return listenToEvent<SessionStatusPayload>('session-status-changed', (payload) => {
      if (targets.has(payload.sessionId)) void countLiveTargets(id, armed);
    });
  });

  let notice = $derived(wakeupNotice(wakeup, liveTargets, new Date(minuteNow.now())));
</script>

<Alert.Root class="mt-3" data-testid="session-wakeup-notice">
  <!-- A bare icon, not the shared Spinner: the alert lays itself out around
       an svg that is its direct child. -->
  <LoaderCircle
    class="animate-spin text-[var(--text-muted)]"
    data-testid="session-wakeup-spinner"
  />
  <Alert.Description>
    <div class="wakeup-body">
      <span data-testid="session-wakeup-message">{notice.message}</span>
      {#if notice.checkIn}
        <span class="wakeup-check-in" data-testid="session-wakeup-check-in">{notice.checkIn}</span>
      {/if}
    </div>
  </Alert.Description>
  <Alert.Action>
    <Button
      variant="outline"
      size="xs"
      onclick={onStopWaiting}
      disabled={stopping}
      title={STOP_WAITING_TITLE}
    >
      Stop waiting
    </Button>
  </Alert.Action>
</Alert.Root>

<style>
  .wakeup-body {
    display: flex;
    flex-direction: column;
    align-items: flex-start;
    gap: 4px;
  }

  .wakeup-check-in {
    color: var(--text-muted);
    font-size: var(--size-xs);
  }
</style>
