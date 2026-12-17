<!--
  Spinner.svelte — the busy icon: an arc turning once a second.

  The outer box never moves. Inside it the frame is the icon's own box, and
  the icon turns about the frame's centre on a CSS transform animation.
  Where that centre is comes from the frame's size as a length (container
  query units), never from a percentage or an offset in layout: see the
  rotor's rule.

  The icon is whatever size its host lays an SVG out at. Buttons, menu items
  and badges size the SVGs inside them from their own stylesheets, some with
  `!important`, and `size` is only the SVG's width and height attributes,
  which any such rule overrides. Nothing here sets a size against the host.
  The frame wraps an empty SVG that takes the host's size the way the icon
  itself would, so the footprint is the host's; the drawing is a second SVG
  the same rules size the same way.

  The animation only runs while the icon can be seen: its workspace layer is
  showing, the document is visible and the outer box is in the viewport.
  Otherwise it is paused where it is and picks up from there. Running it
  everywhere kept WebKit restyling for every spinner on a covered layer or
  inside a card that `content-visibility: auto` had skipped.

  The icon is drawn SCALE times its size and the rotor scales it back
  down. WebKit rasterises a composited layer once, upright, at the size its
  content is painted, and the compositor resamples that bitmap as it turns;
  at the icon's own size that blurred the stroke everywhere but the quarter
  turns. The lens is what paints it larger: a transform inside the rotor's
  layer, so the SVG keeps the host's layout size. Resampling a larger bitmap
  needs the stroke's edge already softened across one device pixel, or it
  aliases instead: that is what the soft edges are.
-->
<script lang="ts" module>
  /** How many times its size the icon is drawn, before the rotor scales it
   *  back, at every display density. At 6 the turning icon measures as sharp
   *  as one redrawn every frame at every size in use, and on a 2x display its
   *  ink varies over a turn within half a point of a redrawn icon's. On a 1x
   *  display it varies about twice as much at 11px and 12px; it takes 10 to
   *  match there, and the layer's memory grows with the square of the
   *  factor. The stylesheet's 6, 0.166667 and 300 (six halves, as a
   *  percentage of the frame) are this number. */
  const SCALE = 6;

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
   *  would only blur it, so it keeps the plain stroke. So does anything that
   *  names no vendor: outside a browser `navigator` can be missing, or be
   *  there without one, as Node's is under a server render. */
  function scalesLayerBitmap(): boolean {
    const vendor: unknown = typeof navigator === 'undefined' ? undefined : navigator.vendor;
    return typeof vendor === 'string' && vendor.startsWith('Apple');
  }
</script>

<script lang="ts">
  import { useWorkspaceLayer } from '../features/layout/workspaceLayer';
  import { watchLayoutWidth } from './layoutWidth';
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

  // The bitmap is resampled whether it is turning or paused (a paused rotor
  // keeps its layer), so the soft edges do not come and go with `spinning`:
  // an icon that stops in view looks exactly as it did turning.
  const softEdges = scalesLayerBitmap();

  // The soft edges are sized against the icon as drawn, which is the host's
  // size where it has one and `size` otherwise (and until the first report).
  let frame = $state<HTMLSpanElement>();
  let laidOut = $state(0);
  $effect(() => {
    if (softEdges && frame) return watchLayoutWidth(frame, (width) => (laidOut = width));
  });
  let drawn = $derived(laidOut || size);
</script>

<!-- The observed box is the outer one, which holds still. The frame is the
     first SVG's box; the gauge covers it and is the size container that
     gives the rotor the frame's size as a length. The rotor,
     the lens and the drawing all start at the frame's corner. -->
<div class="spinner {className}" aria-hidden="true" bind:this={box}>
  <span class="spinner-frame" bind:this={frame}>
    <svg class="spinner-box" width={size} height={size}></svg>
    <span class="spinner-gauge">
      <span class="spinner-rotor" class:spinning>
        <span class="spinner-lens">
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
            {#if softEdges}
              <!-- View box units per CSS pixel, doubled because moving the
                   edge out widens the stroke on both sides: 24 units span the
                   icon. -->
              <g class="spinner-soft" style:--spinner-unit={48 / drawn}>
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
      </span>
    </span>
  </span>
</div>

<style>
  .spinner {
    display: inline-flex;
    align-items: center;
    justify-content: center;
    line-height: 0;
  }

  /* Exactly the box the host gave the icon: it wraps the first SVG and
     nothing else has a say in its size. `fit-content` keeps it that even
     where a caller's class has made the outer box something other than a
     flex container. */
  .spinner-frame {
    position: relative;
    display: block;
    flex: none;
    width: fit-content;
  }

  /* Empty: it is here to be sized by whatever sizes an icon in this host. */
  .spinner-box {
    display: block;
  }

  /* The frame again, as a size container: inside it `50cqw` and `50cqh` are
     half the frame, exactly, as lengths. */
  .spinner-gauge {
    position: absolute;
    inset: 0;
    container-type: size;
  }

  /* The rotor sits on the frame's corner, where the SMIL spinner's SVG sat,
     and turns about the frame's centre: out to the centre, turn, down to a
     sixth, and back by the drawing's own half. The keyframes repeat the
     whole list and differ only in the angle.

     The sixth is written to six places because that is all the production
     CSS minifier keeps of any longer form. It leaves the icon two parts in a
     million over its size, which at 24px is 0.00005px.

     Both distances are lengths because WebKit rounds everything else they
     could be for a composited layer: a `transform-origin` to a whole device
     pixel, the box that a percentage resolves against to whole CSS pixels,
     and an offset in layout inside the layer to a device pixel, which the
     lens then magnifies. Any of the three moves the pivot off the centre of
     an 11px icon at 1x, or of the 9.75px and 11.375px icons that buttons
     ask for, and the arc orbits by up to a pixel. So every box in here has
     its corner on the frame's corner and no size of its own, and the only
     offsets are these two lengths.

     The drawing hangs down and right of that corner, and the layer with it.
     Centred on the pivot instead, the layer reaches up and left of the icon
     by two and a half times its size, and WebKit stops drawing a layer that
     reaches past the top or left of the window like that: the icon goes
     missing near those edges.

     It is one `transform` and not the `translate`, `rotate` and `scale`
     properties around a shorter one: the production CSS minifier folds
     those properties into a `transform` in the same rule, in the wrong
     order or not at all, and the icon lands off its box.

     At rest the list cancels against the lens, so the icon is its own size
     and in its own place before the animation applies.

     The play state is set here, on the rotor, and nowhere above it: a class
     or custom property on an ancestor would restyle that whole subtree. No
     `will-change` either: it would promote every retained spinner. */
  .spinner-rotor {
    position: absolute;
    left: 0;
    top: 0;
    width: 0;
    height: 0;
    transform-origin: 0 0;
    transform: translate(50cqw, 50cqh) scale(0.166667) translate(-300cqw, -300cqh);
    animation: spinner-rotate 1s linear infinite paused;
  }

  .spinner-rotor.spinning {
    animation-play-state: running;
  }

  /* Paints the drawing SCALE times its size into the rotor's layer, from
     the corner. A transform and not a larger layout box: the SVG's size
     belongs to the host. It is not composited itself, so it costs no layer. */
  .spinner-lens {
    display: block;
    width: 0;
    height: 0;
    transform-origin: 0 0;
    transform: scale(6);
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

  /* The true stroke is 2 view box units wide. Under 9.7px on a 1x display
     that is less of a device pixel than the narrowest step gives up, and the
     step would come out negative. */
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
      transform: translate(50cqw, 50cqh) rotate(0deg) scale(0.166667) translate(-300cqw, -300cqh);
    }
    to {
      transform: translate(50cqw, 50cqh) rotate(360deg) scale(0.166667) translate(-300cqw, -300cqh);
    }
  }

  /* The icon stays as the busy mark; only its turning goes. With no
     animation the rotor has no layer, so the icon is painted directly at its
     own size, where the soft edges would blur it. */
  @media (prefers-reduced-motion: reduce) {
    .spinner-rotor {
      animation: none;
      transform: none;
    }

    .spinner-lens {
      transform: none;
    }

    .spinner-soft {
      display: none;
    }

    .spinner-soft ~ .spinner-plain {
      display: inline;
    }
  }
</style>
