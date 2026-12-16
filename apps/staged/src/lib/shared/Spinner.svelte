<!--
  Spinner.svelte — the busy icon: an arc turning once a second.

  The outer box never moves; inside it a square of exactly `size` turns about
  its own centre on a CSS transform animation. The square is the pivot, so it
  must stay square and must not shrink: a flexible or line-height box here
  turns about a point that is not the icon's centre, and the icon wobbles.

  The animation only runs while the icon can be seen: its workspace layer is
  showing, the document is visible and the outer box is in the viewport.
  Otherwise it is paused where it is and picks up from there. Running it
  everywhere kept WebKit restyling for every spinner on a covered layer or
  inside a card that `content-visibility: auto` had skipped.
-->
<script lang="ts">
  import { useWorkspaceLayer } from '../features/layout/workspaceLayer';
  import { watchOnScreen } from './onScreen';

  let {
    size = 16,
    icon = 'loader' as 'loader' | 'refresh',
    class: className = '',
  }: {
    size?: number;
    icon?: 'loader' | 'refresh';
    class?: string;
  } = $props();

  // A layer stays mounted while another covers it (App.svelte), and its
  // spinners still intersect the viewport, so the layer has its own say.
  const layer = useWorkspaceLayer();

  let box: HTMLDivElement;
  // Paused until the first report: see watchOnScreen.
  let onScreen = $state(false);
  $effect(() => watchOnScreen(box, (value) => (onScreen = value)));

  let spinning = $derived(layer.visible && onScreen);
</script>

<!-- The observed box is this one: the rotor's own box turns with it. -->
<div class="spinner {className}" aria-hidden="true" bind:this={box}>
  <span class="spinner-rotor" class:spinning style:width="{size}px" style:height="{size}px">
    <svg
      class="spinner-svg"
      xmlns="http://www.w3.org/2000/svg"
      width={size}
      height={size}
      viewBox="0 0 24 24"
      fill="none"
      stroke="currentColor"
      stroke-width="2"
      stroke-linecap="round"
      stroke-linejoin="round"
    >
      {#if icon === 'loader'}
        <path d="M21 12a9 9 0 1 1-6.219-8.56" />
      {:else}
        <path d="M21 12a9 9 0 1 1-9 9 9 9 0 0 1 9-9Z" />
        <path d="M21 12v0" />
      {/if}
    </svg>
  </span>
</div>

<style>
  .spinner {
    display: inline-flex;
    align-items: center;
    justify-content: center;
    line-height: 0;
  }

  /* The centre is written into the keyframes rather than left to
     `transform-origin`: WebKit rounds a composited layer's origin to a whole
     device pixel, so at 1x an 11px or 13px square (centre on a half pixel)
     turned about a point half a pixel off on each axis and the arc orbited
     by 0.7px. A translate is not rounded, and percentages resolve against
     this box, so the pivot is the exact centre at any size and scale.

     The play state is set here, on the rotor, and nowhere above it: a class
     or custom property on an ancestor would restyle that whole subtree. No
     `will-change` either: it would promote every retained spinner. */
  .spinner-rotor {
    display: block;
    flex: none;
    transform-origin: 0 0;
    animation: spinner-rotate 1s linear infinite paused;
  }

  .spinner-rotor.spinning {
    animation-play-state: running;
  }

  .spinner-svg {
    display: block;
    overflow: visible;
  }

  .spinner.danger .spinner-svg {
    color: var(--ui-danger);
  }

  @keyframes spinner-rotate {
    from {
      transform: translate(50%, 50%) rotate(0deg) translate(-50%, -50%);
    }
    to {
      transform: translate(50%, 50%) rotate(360deg) translate(-50%, -50%);
    }
  }

  /* The icon stays as the busy mark; only its turning goes. */
  @media (prefers-reduced-motion: reduce) {
    .spinner-rotor {
      animation: none;
    }
  }
</style>
