<!--
  Test stub for BranchTimeline: renders only its "adding..." rows (pendingAdds)
  as plain elements, so component tests can tell when the card shows its
  timeline and watch a drop's or pick's rows come and go without the real
  timeline's rows and menus. A button stands in for clicking a note row, so a
  test can open the card's note dialog, another for the timeline's "New
  note", which opens the card's new-session dialog, another for picking
  "Start in parallel" on a queued commit row's menu, and one button per
  session on the timeline (its rows' and its placeholder rows') stands in for
  clicking a queued, running or failed row, which opens the row's session.
  The stub offers that button for a finished row's session too, so it says
  nothing about which rows the real timeline opens a session for:
  `timeline/BranchTimeline.component.test.ts` clicks the real rows.
-->
<script lang="ts">
  import type { BranchTimeline } from '../../../types';
  import type { PendingAdd } from '../../branches/timelineImages';
  import type { NoteClickInfo } from '../noteFreshness';

  let {
    timeline,
    pendingAdds = [],
    pendingItems = [],
    onNoteClick,
    onNewNote,
    onSessionClick,
    remote = false,
    onStartQueuedInParallel,
  }: {
    timeline?: BranchTimeline;
    pendingAdds?: PendingAdd[];
    pendingItems?: { sessionId?: string }[];
    onNoteClick?: (note: NoteClickInfo) => void;
    onNewNote?: () => void;
    onSessionClick?: (sessionId: string) => void;
    remote?: boolean;
    onStartQueuedInParallel?: (sessionId: string) => void;
  } = $props();

  // Once each: a session can be on the timeline and still have a placeholder.
  let sessionIds = $derived([
    ...new Set(
      [
        ...(timeline?.commits ?? []),
        ...(timeline?.notes ?? []),
        ...(timeline?.reviews ?? []),
        ...pendingItems,
      ].flatMap((item) => (item.sessionId ? [item.sessionId] : []))
    ),
  ]);
</script>

<div data-testid="branch-timeline" data-remote={remote}>
  <button
    type="button"
    data-testid="start-in-parallel"
    onclick={() => onStartQueuedInParallel?.('queued-session')}>Start in parallel</button
  >
  <button
    type="button"
    data-testid="open-note"
    onclick={() =>
      onNoteClick?.({
        noteId: 'note-1',
        title: 'Plan',
        content: 'Body',
        sessionId: 'note-session',
        updatedAt: 1,
      })}>Plan</button
  >
  <button type="button" data-testid="new-note" onclick={() => onNewNote?.()}>New note</button>
  {#each sessionIds as sessionId (sessionId)}
    <button
      type="button"
      data-testid="open-session"
      data-session-id={sessionId}
      onclick={() => onSessionClick?.(sessionId)}>{sessionId}</button
    >
  {/each}
  {#each pendingAdds as add (add.key)}
    <div data-testid="pending-add" data-type={add.type} data-title={add.title}></div>
  {/each}
</div>
