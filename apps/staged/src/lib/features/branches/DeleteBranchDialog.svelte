<!--
  DeleteBranchDialog.svelte - Confirmation for deleting one branch of a project

  Driven by a BranchDeletion. The branch's siblings on the same repository
  stay; when it is the repository's last branch in the project, the dialog
  says the repository goes with it.
-->
<script lang="ts">
  import * as AlertDialog from '$lib/components/ui/alert-dialog';
  import type { BranchDeletion } from './branchDeletion.svelte';

  interface Props {
    deletion: BranchDeletion;
  }

  let { deletion }: Props = $props();
</script>

<AlertDialog.Root
  open={deletion.pending !== null}
  onOpenChange={(open) => !open && deletion.cancel()}
>
  <AlertDialog.Content>
    {#if deletion.pending}
      {@const { branch, removesRepo } = deletion.pending}
      <AlertDialog.Header>
        <AlertDialog.Title>Delete Branch</AlertDialog.Title>
        <AlertDialog.Description>
          {`Delete branch "${branch.branchName}"? This removes it from the project along with its local worktree/remote workspace.`}
          {#if removesRepo}
            {` It is the only branch of ${removesRepo} in this project, so the repository is removed from the project too.`}
          {/if}
        </AlertDialog.Description>
      </AlertDialog.Header>
      <AlertDialog.Footer>
        <AlertDialog.Cancel>Cancel</AlertDialog.Cancel>
        <AlertDialog.Action variant="destructive" onclick={() => void deletion.confirm()}>
          Delete
        </AlertDialog.Action>
      </AlertDialog.Footer>
    {/if}
  </AlertDialog.Content>
</AlertDialog.Root>
