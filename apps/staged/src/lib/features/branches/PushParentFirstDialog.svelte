<!--
  PushParentFirstDialog — shown when "New Branch on Top…" finds commits on
  the branch that origin lacks.

  A branch on top of this one starts from this one's branch on origin, so
  the branch is pushed first. The dialog says why, offers the push, waits for
  it, and then hands over to the add-branch form. Driven by a NewBranchOnTop,
  which holds the steps; this watches the card's push for it.

  "Check Again", after a push that failed, asks the app with the dialog
  open: closing it for the check would be an exit, a focus-trap release and
  a scroll-lock toggle, followed by a second entry onto the offer.
-->
<script lang="ts">
  import * as Dialog from '$lib/components/ui/dialog';
  import { Button } from '$lib/components/ui/button';
  import Spinner from '../../shared/Spinner.svelte';
  import type { NewBranchOnTop, OnTopPushState } from './newBranchOnTop.svelte';

  interface Props {
    flow: NewBranchOnTop;
    branchName: string;
    /** The card's push, as the push state store has it. */
    pushState: OnTopPushState | null;
  }

  let { flow, branchName, pushState }: Props = $props();

  const step = $derived(flow.step);
  const open = $derived(flow.showsDialog);

  // The push the user asked for settles in the push state store, which the
  // session listener updates. Each change is the flow's to read.
  $effect(() => {
    pushState?.state;
    if (flow.step.step === 'pushing') void flow.pushProgressed();
  });
</script>

<Dialog.Root {open} onOpenChange={(next) => !next && flow.cancel()}>
  <Dialog.Content class="sm:max-w-[440px] gap-4">
    <Dialog.Header>
      <Dialog.Title>Push Before Adding on Top</Dialog.Title>
    </Dialog.Header>

    {#if step.step === 'offer'}
      <div class="push-first" data-push-first-step="offer">
        <p class="push-first-reason">{step.blocker.reason}</p>
        {#if step.blocker.canPush}
          <p class="push-first-hint">The new branch form opens once the push has landed.</p>
        {/if}
        <Dialog.Footer>
          <Button type="button" variant="outline" onclick={() => flow.cancel()}>Cancel</Button>
          {#if step.blocker.canPush}
            <Button type="button" onclick={() => void flow.pushAndContinue()}>
              Push and Continue
            </Button>
          {/if}
        </Dialog.Footer>
      </div>
    {:else if step.step === 'pushing'}
      <div class="push-first" data-push-first-step="pushing">
        <p class="push-first-reason push-first-progress" role="status">
          <Spinner size={14} />
          <span>
            {pushState?.state === 'queued'
              ? `The push of '${branchName}' is waiting for the branch's current work to finish.`
              : `Pushing '${branchName}'…`}
          </span>
        </p>
        <p class="push-first-hint">
          The new branch form opens once the push has landed. Closing this leaves the push running
          and opens nothing.
        </p>
        <Dialog.Footer>
          <Button type="button" variant="outline" onclick={() => flow.cancel()}>Close</Button>
        </Dialog.Footer>
      </div>
    {:else if step.step === 'failed'}
      <div class="push-first" data-push-first-step="failed">
        <p class="push-first-error" role="alert">{step.reason}</p>
        <p class="push-first-hint">No branch was added.</p>
        <Dialog.Footer>
          <Button type="button" variant="outline" onclick={() => flow.cancel()}>Close</Button>
          <Button type="button" onclick={() => void flow.checkAgain()}>Check Again</Button>
        </Dialog.Footer>
      </div>
    {:else if step.step === 'rechecking'}
      <div class="push-first" data-push-first-step="rechecking">
        <p class="push-first-reason push-first-progress" role="status">
          <Spinner size={14} />
          <span>Checking whether '{branchName}' is pushed…</span>
        </p>
        <p class="push-first-hint">The new branch form opens if nothing is left unpushed.</p>
        <Dialog.Footer>
          <Button type="button" variant="outline" onclick={() => flow.cancel()}>Close</Button>
        </Dialog.Footer>
      </div>
    {/if}
  </Dialog.Content>
</Dialog.Root>

<style>
  .push-first {
    display: flex;
    flex-direction: column;
    gap: 10px;
  }

  .push-first-reason,
  .push-first-error,
  .push-first-hint {
    margin: 0;
    font-size: var(--size-sm);
    line-height: 1.45;
    overflow-wrap: anywhere;
  }

  .push-first-reason {
    color: var(--text-primary);
  }

  .push-first-progress {
    display: flex;
    align-items: center;
    gap: 8px;
  }

  .push-first-hint {
    color: var(--text-muted);
    font-size: var(--size-xs);
  }

  .push-first-error {
    color: var(--ui-danger);
  }
</style>
