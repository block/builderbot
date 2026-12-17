<!--
  A Spinner inside the app's real Button, the way call sites nest one: the
  button's own classes, and the caller's, decide how large an SVG inside it
  is laid out.
-->
<script lang="ts">
  import { Button, type ButtonSize, type ButtonVariant } from '$lib/components/ui/button';
  import Spinner from '../Spinner.svelte';

  let {
    variant,
    size,
    class: className,
    spinner,
    label = '',
  }: {
    variant?: ButtonVariant;
    size?: ButtonSize;
    class?: string;
    spinner: number;
    label?: string;
  } = $props();
</script>

<Button {variant} {size} class={className} disabled>
  <Spinner size={spinner} />{label}
</Button>
