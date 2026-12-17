<!--
  RestackChildrenDialog — offer to restack and force-push the branches
  stacked on a branch.

  Opened from "Restack Children…" in the card's menu, and after "Rebase and
  force push" on a branch that has branches stacked on it. It reads the plan
  when it opens, which queues nothing, and shows the branches in the order
  their restacks run with the ones that are left out and why. Nothing is
  queued until it is confirmed (see restackChildren.ts). A plan that leaves
  every branch out has nothing to confirm: it lists them and can be closed.
-->
<script lang="ts">
  import * as Dialog from '$lib/components/ui/dialog';
  import { Button } from '$lib/components/ui/button';
  import Spinner from '../../shared/Spinner.svelte';
  import type { RestackChildrenPlan, RestackChildrenResponse } from '../../types';
  import {
    restackChildrenCopy,
    restackLeftOutHeading,
    restackNothingCopy,
    restackQueuedSummary,
    restackStepLabel,
  } from './restackChildren';

  interface Props {
    open: boolean;
    branchName: string;
    /** Opened by "Rebase and force push" on the branch, not from the menu. */
    afterRewrite?: boolean;
    /** Read what would be queued. A rejection is the app's refusal. */
    onPlan: () => Promise<RestackChildrenPlan>;
    /** Queue it. A rejection is shown in the dialog, which stays open. */
    onRestack: () => Promise<RestackChildrenResponse>;
  }

  let {
    open = $bindable(false),
    branchName,
    afterRewrite = false,
    onPlan,
    onRestack,
  }: Props = $props();

  let plan = $state<RestackChildrenPlan | null>(null);
  /** Why there is no plan: the app's refusal. */
  let refusal = $state<string | null>(null);
  let error = $state<string | null>(null);
  let queueing = $state(false);
  let queued = $state<RestackChildrenResponse | null>(null);
  let wasOpen = false;
  // A plan that answers after the dialog was closed and opened again is not
  // this opening's.
  let opening = 0;

  // Null for a plan with no steps, which is shown as its own state.
  const copy = $derived(plan ? restackChildrenCopy(plan, afterRewrite) : null);

  $effect(() => {
    if (open && !wasOpen) void loadPlan();
    wasOpen = open;
  });

  function errorMessage(e: unknown): string {
    if (e instanceof Error) return e.message;
    return String(e);
  }

  async function loadPlan() {
    const mine = ++opening;
    plan = null;
    refusal = null;
    error = null;
    queueing = false;
    queued = null;
    try {
      const read = await onPlan();
      if (mine === opening) plan = read;
    } catch (e) {
      if (mine === opening) refusal = errorMessage(e);
    }
  }

  function requestClose() {
    if (queueing) return;
    open = false;
  }

  async function confirm() {
    if (queueing || !plan || plan.steps.length === 0) return;
    queueing = true;
    error = null;
    try {
      queued = await onRestack();
    } catch (e) {
      error = errorMessage(e);
    } finally {
      queueing = false;
    }
  }
</script>

<Dialog.Root bind:open={() => open, (nextOpen) => (nextOpen ? (open = true) : requestClose())}>
  <Dialog.Content class="sm:max-w-[460px] gap-4">
    <Dialog.Header>
      <Dialog.Title>{queued ? 'Restacks Queued' : 'Restack Children'}</Dialog.Title>
    </Dialog.Header>

    {#if queued}
      <div class="restack-children" data-restack-children-step="queued">
        <p class="restack-lead">{restackQueuedSummary(queued)}</p>
        <ul class="restack-list">
          {#each queued.queued as step (step.branchId)}
            <li><span class="branch-name">{step.branchName}</span></li>
          {/each}
        </ul>
        {#if queued.leftOut.length > 0}
          <p class="restack-hint">{restackLeftOutHeading(queued.leftOut)}</p>
          <ul class="restack-list left-out">
            {#each queued.leftOut as left (left.branchId)}
              <li>
                <span class="branch-name">{left.branchName}</span>
                <span class="restack-reason">{left.reason}</span>
              </li>
            {/each}
          </ul>
        {/if}
        <Dialog.Footer>
          <Button type="button" onclick={requestClose}>Done</Button>
        </Dialog.Footer>
      </div>
    {:else if refusal}
      <div class="restack-children" data-restack-children-step="refused">
        <p class="restack-lead" role="alert">{refusal}</p>
        <Dialog.Footer>
          <Button type="button" variant="outline" onclick={requestClose}>Close</Button>
        </Dialog.Footer>
      </div>
    {:else if plan && copy}
      <div class="restack-children" data-restack-children-step="plan">
        <p class="restack-lead">{copy.intro}</p>
        <ol class="restack-list">
          {#each plan.steps as step (step.branchId)}
            <li style:--restack-depth={Math.min(step.depth, 4) - 1}>
              <span class="branch-name">{restackStepLabel(step)}</span>
            </li>
          {/each}
        </ol>
        {#if plan.leftOut.length > 0}
          <p class="restack-hint">{restackLeftOutHeading(plan.leftOut)}</p>
          <ul class="restack-list left-out">
            {#each plan.leftOut as left (left.branchId)}
              <li>
                <span class="branch-name">{left.branchName}</span>
                <span class="restack-reason">{left.reason}</span>
              </li>
            {/each}
          </ul>
        {/if}
        {#each copy.consequences as consequence (consequence)}
          <p class="restack-hint">{consequence}</p>
        {/each}
        {#if error}
          <p class="restack-error" role="alert">{error}</p>
        {/if}
        <Dialog.Footer>
          <Button type="button" variant="outline" onclick={requestClose} disabled={queueing}>
            Not Now
          </Button>
          <Button type="button" onclick={confirm} disabled={queueing}>
            {#if queueing}
              <Spinner size={14} />
              <span>{copy.submitting}</span>
            {:else}
              {copy.submit}
            {/if}
          </Button>
        </Dialog.Footer>
      </div>
    {:else if plan}
      {@const nothing = restackNothingCopy(plan)}
      <div class="restack-children" data-restack-children-step="nothing">
        <p class="restack-lead">{nothing.lead}</p>
        {#if plan.leftOut.length > 0}
          <ul class="restack-list left-out">
            {#each plan.leftOut as left (left.branchId)}
              <li>
                <span class="branch-name">{left.branchName}</span>
                <span class="restack-reason">{left.reason}</span>
              </li>
            {/each}
          </ul>
        {/if}
        <p class="restack-hint">{nothing.note}</p>
        <Dialog.Footer>
          <Button type="button" variant="outline" onclick={requestClose}>Close</Button>
        </Dialog.Footer>
      </div>
    {:else}
      <div class="restack-children" data-restack-children-step="loading">
        <p class="restack-hint restack-loading">
          <Spinner size={14} />
          <span>Reading the branches stacked on {branchName}…</span>
        </p>
        <Dialog.Footer>
          <Button type="button" variant="outline" onclick={requestClose}>Cancel</Button>
        </Dialog.Footer>
      </div>
    {/if}
  </Dialog.Content>
</Dialog.Root>

<style>
  .restack-children {
    display: flex;
    flex-direction: column;
    gap: 12px;
  }

  .restack-lead {
    margin: 0;
    color: var(--text-primary);
    font-size: var(--size-sm);
    overflow-wrap: anywhere;
  }

  .restack-hint {
    margin: 0;
    font-size: 12px;
    color: var(--text-faint);
  }

  .restack-loading {
    display: flex;
    align-items: center;
    gap: 8px;
  }

  .restack-list {
    margin: 0;
    padding: 0;
    list-style: none;
    display: flex;
    flex-direction: column;
    gap: 4px;
    font-size: var(--size-xs);
    color: var(--text-primary);
  }

  .restack-list li {
    display: flex;
    flex-direction: column;
    gap: 2px;
    padding-left: calc(var(--restack-depth, 0) * 14px);
    overflow-wrap: anywhere;
  }

  .branch-name {
    font-family: var(--font-mono, ui-monospace, monospace);
  }

  .restack-reason {
    color: var(--text-faint);
  }

  .restack-error {
    margin: 0;
    color: var(--ui-danger);
    font-size: var(--size-xs);
    overflow-wrap: anywhere;
  }
</style>
