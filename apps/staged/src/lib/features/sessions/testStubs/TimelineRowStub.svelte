<!--
  Test stub for TimelineRow: records the row state a parent hands it (type,
  title, subtitle, session) as data attributes and exposes its body click,
  Resume and Delete callbacks as plain buttons, so component tests can assert
  on and drive a list's rows without the real row's markup. A row given no
  `onItemClick` has no "Open" button: it has nothing to open. The Resume
  button is labelled as the real row labels it: `resumeLabel`, "Resume" by
  default.
-->
<script lang="ts">
  let {
    type,
    title,
    secondaryMeta,
    sessionId,
    deleting = false,
    onItemClick,
    onResumeClick,
    resumeLabel = 'Resume',
    onDeleteClick,
  }: {
    type: string;
    title: string;
    secondaryMeta?: string;
    sessionId?: string;
    deleting?: boolean;
    onItemClick?: () => void;
    onResumeClick?: () => void;
    resumeLabel?: string;
    onDeleteClick?: (opts?: { altKey: boolean }) => void;
  } = $props();
</script>

<div
  data-testid="timeline-row"
  data-type={type}
  data-title={title}
  data-secondary-meta={secondaryMeta ?? ''}
  data-session-id={sessionId ?? ''}
  data-deleting={deleting}
>
  {#if onItemClick}
    <button type="button" data-testid="row-open" onclick={() => onItemClick()}>Open</button>
  {/if}
  {#if onResumeClick}
    <button type="button" data-testid="row-resume" onclick={() => onResumeClick()}>
      {resumeLabel}
    </button>
  {/if}
  {#if onDeleteClick}
    <button
      type="button"
      data-testid="row-delete"
      onclick={(e) => onDeleteClick({ altKey: e.altKey })}
    >
      Delete
    </button>
  {/if}
</div>
