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

  The icon is drawn SCALE times its size and the keyframes scale it back
  down. WebKit rasterises a composited layer once, upright, at the size it is
  laid out, and the compositor resamples that bitmap as it turns; at the
  icon's own size that blurred the stroke everywhere but the quarter turns.
  Resampling a larger bitmap needs the stroke's edge already softened across
  one device pixel, or it aliases instead: that is what the soft edges are.
-->
<script lang="ts" module>
  /** How many times its size the icon is drawn, before the keyframes scale it
   *  back. 10 is the smallest factor at which the turning icon measured as
   *  steady and as sharp as one redrawn every frame, at every size in use;
   *  the stylesheet's 0.1 and -500% are this number. */
  const SCALE = 10;

  /** The stroke's edge as SCALE steps across one device pixel, widest first:
   *  how far each step's edge sits outside the true edge, in device pixels,
   *  and the opacity that gives every step the same weight once they are
   *  stacked. The steps are spaced so that, after the compositor's bilinear
   *  filter, the edge is as wide as plain antialiasing would have drawn it. */
  const EDGE_SPACING = Math.sqrt((1 - 3 / SCALE ** 2) / (SCALE ** 2 - 1));
  const SOFT_EDGES = Array.from({ length: SCALE }, (_, step) => ({
    offset: (EDGE_SPACING * ((SCALE - 1) / 2 - step)).toFixed(4),
    opacity: (1 / (SCALE - step)).toFixed(4),
  }));

  const PATHS = {
    loader: ['M21 12a9 9 0 1 1-6.219-8.56'],
    refresh: ['M21 12a9 9 0 1 1-9 9 9 9 0 0 1 9-9Z', 'M21 12v0'],
  };

  /** Whether the compositor scales the layer's bitmap down, as WebKit does.
   *  Chromium rasterises the layer at the size it ends up, where soft edges
   *  would only blur it, so it keeps the plain stroke. */
  function scalesLayerBitmap(): boolean {
    return typeof navigator !== 'undefined' && navigator.vendor.startsWith('Apple');
  }
</script>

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

  // Only a turning icon is resampled, so only it carries the soft edges; the
  // rest stay one path each.
  const softEdges = scalesLayerBitmap();
</script>

<!-- The observed box is this one: the rotor's own box turns with it. The
     rotor stays `size` square, so the layout is the icon's; the larger
     drawing overflows it down and right and the transform brings it back.
     The drawing's size is inline as well as an attribute: buttons, menu
     items and badges size the SVGs inside them from their own stylesheets,
     and a drawing that is not SCALE times the rotor turns off centre. -->
<div class="spinner {className}" aria-hidden="true" bind:this={box}>
  <span class="spinner-rotor" class:spinning style:width="{size}px" style:height="{size}px">
    <svg
      class="spinner-svg"
      xmlns="http://www.w3.org/2000/svg"
      width={size * SCALE}
      height={size * SCALE}
      style:width="{size * SCALE}px"
      style:height="{size * SCALE}px"
      viewBox="0 0 24 24"
      fill="none"
      stroke="currentColor"
      stroke-width="2"
      stroke-linecap="round"
      stroke-linejoin="round"
    >
      {#if spinning && softEdges}
        <!-- View box units per CSS pixel, doubled because moving the edge out
             widens the stroke on both sides: 24 units span `size` pixels. -->
        <g class="spinner-soft" style:--spinner-unit={48 / size}>
          {#each SOFT_EDGES as edge (edge.offset)}
            {#each PATHS[icon] as d (d)}
              <path {d} stroke-opacity={edge.opacity} style:--spinner-edge={edge.offset} />
            {/each}
          {/each}
        </g>
      {/if}
      {#each PATHS[icon] as d (d)}
        <path class="spinner-plain" {d} />
      {/each}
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
     this box, so the pivot is the exact centre at any size and scale. The
     last translate is the centre of the drawing, SCALE times this box.

     The resting transform is the first keyframe (about a 0 0 origin the
     translates cancel), so the icon is its own size wherever the animation
     is off.

     The play state is set here, on the rotor, and nowhere above it: a class
     or custom property on an ancestor would restyle that whole subtree. No
     `will-change` either: it would promote every retained spinner. */
  .spinner-rotor {
    display: block;
    flex: none;
    transform-origin: 0 0;
    transform: scale(0.1);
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

  /* One device pixel in CSS pixels: the soft edges are measured in the
     pixels the compositor resamples to. */
  .spinner-soft {
    --spinner-device-px: 1;
  }

  @media (min-resolution: 1.5dppx) {
    .spinner-soft {
      --spinner-device-px: 0.5;
    }
  }

  @media (min-resolution: 2.5dppx) {
    .spinner-soft {
      --spinner-device-px: 0.3333;
    }
  }

  /* The true stroke is 2 view box units wide. At 10px on a 1x display it is
     under a device pixel, and the narrowest step would come out negative. */
  .spinner-soft path {
    stroke-width: max(
      0px,
      calc(2px + var(--spinner-edge) * var(--spinner-unit) * var(--spinner-device-px) * 1px)
    );
  }

  .spinner-soft ~ .spinner-plain {
    display: none;
  }

  @keyframes spinner-rotate {
    from {
      transform: translate(50%, 50%) rotate(0deg) scale(0.1) translate(-500%, -500%);
    }
    to {
      transform: translate(50%, 50%) rotate(360deg) scale(0.1) translate(-500%, -500%);
    }
  }

  /* The icon stays as the busy mark; only its turning goes. A still icon is
     drawn at its own size, where the soft edges would blur it. */
  @media (prefers-reduced-motion: reduce) {
    .spinner-rotor {
      animation: none;
    }

    .spinner-soft {
      display: none;
    }

    .spinner-soft ~ .spinner-plain {
      display: inline;
    }
  }
</style>
