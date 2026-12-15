<!--
  ChangeBaseDialog — give a branch another base.

  Opened from "Change Base…" in the card's menu, it changes the base and then
  offers a restack. Opened from the "parent merged" chip, on the merged
  parent's own base, it restacks as part of the same step, and "Create PR"
  on such a branch opens it the same way, with the reason. Either way the
  app retargets an open pull request on GitHub before it writes the base, so
  a refusal is shown here with nothing changed (see changeBase.ts).
-->
<script lang="ts" module>
  let inputCounter = 0;
</script>

<script lang="ts">
  import { tick } from 'svelte';
  import * as Dialog from '$lib/components/ui/dialog';
  import { Button } from '$lib/components/ui/button';
  import { Input } from '$lib/components/ui/input';
  import { Label } from '$lib/components/ui/label';
  import Spinner from '../../shared/Spinner.svelte';
  import { autofocusOnOpen } from '../../shared/focusAfterDialogEnter';
  import { NO_SAFARI_AUTOFILL } from '../../shared/safariAutofill';
  import { formatBaseBranch } from './branchCardHelpers';
  import { changeBaseCopy, changeBaseRefusal, type ChangeBaseMode } from './changeBase';

  interface Props {
    open: boolean;
    mode?: ChangeBaseMode;
    branchName: string;
    /** The branch's base as stored, with or without `origin/`. */
    currentBase: string;
    /** The base the field opens on. Left out, it opens on the current one. */
    initialBase?: string | null;
    /** The pull request the change retargets on GitHub, when there is one
     *  (see `retargetedPrNumber`). */
    prNumber?: number | null;
    /** Change the base. A rejection is shown in the dialog, which stays open. */
    onChangeBase?: (baseBranch: string) => unknown | Promise<unknown>;
    /** Start the branch's rebase onto its base. Left out when it cannot run. */
    onRestack?: () => void | Promise<void>;
    /** Why `onRestack` is left out, for the dialog opened to restack. */
    restackUnavailableReason?: string | null;
    /** Why the dialog opened, when something other than a request to change
     *  the base opened it (see `retargetBeforePrReason`). */
    reason?: string | null;
  }

  let {
    open = $bindable(false),
    mode = 'change',
    branchName,
    currentBase,
    initialBase = null,
    prNumber = null,
    onChangeBase,
    onRestack,
    restackUnavailableReason = null,
    reason = null,
  }: Props = $props();

  const inputId = `change-base-${++inputCounter}`;
  let draft = $state('');
  let error = $state<string | null>(null);
  let changing = $state(false);
  /** The base the branch was just given, while the restack is on offer. */
  let changedTo = $state<string | null>(null);
  let inputElement = $state<HTMLInputElement | null>(null);
  let wasOpen = false;

  const copy = $derived(
    changeBaseCopy(
      mode,
      prNumber,
      onRestack ? null : (restackUnavailableReason ?? 'it cannot be rebased')
    )
  );
  // The restack runs with the change, with no second question.
  const restacksWithChange = $derived(mode === 'retarget-and-restack' && !!onRestack);

  $effect(() => {
    if (open && !wasOpen) {
      draft = formatBaseBranch(initialBase ?? currentBase);
      error = null;
      changing = false;
      changedTo = null;
      void tick().then(() =>
        autofocusOnOpen(inputElement, (el) => {
          el.focus();
          el.select();
        })
      );
    }
    wasOpen = open;
  });

  function errorMessage(e: unknown): string {
    if (e instanceof Error) return e.message;
    return String(e);
  }

  function requestClose() {
    if (changing) return;
    open = false;
  }

  async function handleSubmit(e: SubmitEvent) {
    e.preventDefault();
    if (changing) return;

    const refusal = changeBaseRefusal(draft, currentBase);
    if (refusal) {
      error = refusal;
      return;
    }

    const base = formatBaseBranch(draft.trim());
    changing = true;
    error = null;
    try {
      await onChangeBase?.(base);
    } catch (e) {
      error = errorMessage(e);
      changing = false;
      return;
    }
    changing = false;
    if (restacksWithChange) {
      open = false;
      void onRestack?.();
    } else if (onRestack) {
      changedTo = base;
    } else {
      open = false;
    }
  }

  function restackNow() {
    open = false;
    void onRestack?.();
  }
</script>

<Dialog.Root bind:open={() => open, (nextOpen) => (nextOpen ? (open = true) : requestClose())}>
  <Dialog.Content class="sm:max-w-[440px] gap-4">
    <Dialog.Header>
      <Dialog.Title>{changedTo ? 'Base Changed' : copy.title}</Dialog.Title>
    </Dialog.Header>

    {#if changedTo}
      <div class="change-base-form" data-change-base-step="restack-offer">
        <p class="change-base-done">
          <span class="branch-name">{branchName}</span> is now based on
          <span class="branch-name">{changedTo}</span>. It has not been rebased.
        </p>
        <p class="change-base-hint">
          Restack rebases the branch's own commits onto {changedTo}.
        </p>
        <Dialog.Footer>
          <Button type="button" variant="outline" onclick={requestClose}>Not Now</Button>
          <Button type="button" onclick={restackNow}>Restack</Button>
        </Dialog.Footer>
      </div>
    {:else}
      <form class="change-base-form" onsubmit={handleSubmit}>
        {#if reason}
          <p class="change-base-reason" role="note">{reason}</p>
        {/if}
        <div class="change-base-field">
          <Label for={inputId}>New base for {branchName}</Label>
          <Input
            id={inputId}
            {...NO_SAFARI_AUTOFILL}
            bind:ref={inputElement}
            bind:value={draft}
            disabled={changing}
            placeholder="main"
            autocorrect="off"
            autocapitalize="off"
            spellcheck="false"
            aria-invalid={error ? 'true' : undefined}
            oninput={() => (error = null)}
          />
        </div>

        {#each copy.consequences as consequence (consequence)}
          <p class="change-base-hint">{consequence}</p>
        {/each}

        {#if error}
          <p class="change-base-error" role="alert">{error}</p>
        {/if}

        <Dialog.Footer>
          <Button type="button" variant="outline" onclick={requestClose} disabled={changing}>
            Cancel
          </Button>
          <Button type="submit" disabled={changing}>
            {#if changing}
              <Spinner size={14} />
              <span>{copy.submitting}</span>
            {:else}
              {copy.submit}
            {/if}
          </Button>
        </Dialog.Footer>
      </form>
    {/if}
  </Dialog.Content>
</Dialog.Root>

<style>
  .change-base-form {
    display: flex;
    flex-direction: column;
    gap: 12px;
  }

  .change-base-field {
    display: flex;
    flex-direction: column;
    gap: 8px;
  }

  .change-base-hint,
  .change-base-reason,
  .change-base-done {
    margin: 0;
    font-size: 12px;
    color: var(--text-faint);
  }

  .change-base-reason,
  .change-base-done {
    color: var(--text-primary);
    font-size: var(--size-sm);
  }

  .branch-name {
    font-family: var(--font-mono, ui-monospace, monospace);
  }

  .change-base-error {
    margin: 0;
    color: var(--ui-danger);
    font-size: var(--size-xs);
    overflow-wrap: anywhere;
  }
</style>
