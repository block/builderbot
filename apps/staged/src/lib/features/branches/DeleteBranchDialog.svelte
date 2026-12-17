<!--
  DeleteBranchDialog.svelte - Confirmation for deleting one branch of a project

  Driven by a BranchDeletion. The branch's siblings on the same repository
  stay; when it is the repository's last branch in the project, the dialog
  says the repository goes with it.

  The branches stacked on it stay too, and are listed with what becomes of
  them (DeleteBranchStackNotice). The delete is offered either way. While
  they are being retargeted the dialog stays open and deletes nothing.
-->
<script lang="ts">
  import * as AlertDialog from '$lib/components/ui/alert-dialog';
  import type { BranchDeletion } from './branchDeletion.svelte';
  import DeleteBranchStackNotice from './DeleteBranchStackNotice.svelte';

  interface Props {
    deletion: BranchDeletion;
  }

  let { deletion }: Props = $props();
</script>

<AlertDialog.Root
  bind:open={
    () => deletion.pending !== null,
    (open) => {
      if (!open && !deletion.retargeting) deletion.cancel();
    }
  }
>
  <AlertDialog.Content>
    {#if deletion.pending}
      {@const { branch, removesRepo, stack } = deletion.pending}
      <AlertDialog.Header>
        <AlertDialog.Title>Delete Branch</AlertDialog.Title>
        <AlertDialog.Description>
          {`Delete branch "${branch.branchName}"? This removes it from the project along with its local worktree/remote workspace.`}
          {#if removesRepo}
            {` It is the only branch of ${removesRepo} in this project, so the repository is removed from the project too.`}
          {/if}
        </AlertDialog.Description>
      </AlertDialog.Header>
      {#if stack}
        <DeleteBranchStackNotice
          impact={stack}
          outcomes={deletion.retargetOutcomes}
          retargeting={deletion.retargeting}
          onRetarget={() => void deletion.retargetChildren()}
        />
      {/if}
      <AlertDialog.Footer>
        <AlertDialog.Cancel disabled={deletion.retargeting}>Cancel</AlertDialog.Cancel>
        <AlertDialog.Action
          variant="destructive"
          disabled={deletion.retargeting}
          onclick={() => void deletion.confirm()}
        >
          Delete
        </AlertDialog.Action>
      </AlertDialog.Footer>
    {/if}
  </AlertDialog.Content>
</AlertDialog.Root>
