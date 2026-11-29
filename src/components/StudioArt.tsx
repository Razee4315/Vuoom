import type { JSX } from "solid-js";

type ArtProps = { class?: string };

const decorative = { "aria-hidden": "true", focusable: "false" } as const;

export function ContactSheetArt(props: ArtProps): JSX.Element {
  return (
    <svg
      class={props.class}
      width={144}
      height={80}
      viewBox="0 0 144 80"
      {...decorative}
    >
      <g fill="var(--panel)" stroke="var(--muted)" stroke-width="1.5" stroke-linejoin="round">
        <rect x="23" y="9" width="78" height="46" rx="5" />
        <rect x="32" y="17" width="78" height="46" rx="5" />
        <path d="M46 25h63l10 10v31a5 5 0 0 1-5 5H46a5 5 0 0 1-5-5V30a5 5 0 0 1 5-5Z" />
        <path d="M51 42v-7h9m48 19v7h-9" fill="none" stroke-linecap="round" />
      </g>
      <circle cx="104" cy="36" r="2.75" fill="var(--muted)" />
    </svg>
  );
}

/** Studio-framed preview illustration of the bundled 1600x900 sample recording for Home. */
export function SamplePreviewArt(props: ArtProps): JSX.Element {
  return (
    <svg
      class={props.class}
      viewBox="0 0 640 360"
      preserveAspectRatio="xMidYMid meet"
      {...decorative}
    >
      {/* Subtle studio mat frame */}
      <rect x="0" y="0" width="640" height="360" fill="var(--stage-bg)" />
      <rect
        x="40"
        y="28"
        width="560"
        height="304"
        rx="14"
        fill="var(--panel-2)"
        stroke="var(--line)"
        stroke-width="1.5"
      />
      {/* App window chrome */}
      <path d="M40 60h560" stroke="var(--hairline)" stroke-width="1.5" />
      <circle cx="60" cy="44" r="4" fill="var(--line-strong)" />
      <circle cx="74" cy="44" r="4" fill="var(--line-strong)" />
      <circle cx="88" cy="44" r="4" fill="var(--line-strong)" />
      <rect x="230" y="38" width="180" height="12" rx="6" fill="var(--raised)" />
      {/* Left sidebar in recorded UI */}
      <rect x="56" y="76" width="128" height="238" rx="8" fill="var(--panel)" stroke="var(--hairline)" />
      <rect x="70" y="92" width="100" height="10" rx="4" fill="var(--ink)" opacity="0.85" />
      <rect x="70" y="114" width="76" height="8" rx="4" fill="var(--muted)" opacity="0.45" />
      <rect x="70" y="132" width="88" height="8" rx="4" fill="var(--muted)" opacity="0.35" />
      <rect x="70" y="150" width="64" height="8" rx="4" fill="var(--muted)" opacity="0.3" />
      <rect x="70" y="178" width="100" height="1" fill="var(--hairline)" />
      <rect x="70" y="194" width="82" height="8" rx="4" fill="var(--muted)" opacity="0.35" />
      <rect x="70" y="212" width="70" height="8" rx="4" fill="var(--muted)" opacity="0.3" />
      {/* Main canvas area in recorded UI */}
      <rect x="198" y="76" width="386" height="238" rx="8" fill="var(--panel)" stroke="var(--hairline)" />
      <rect x="220" y="98" width="150" height="14" rx="5" fill="var(--text)" opacity="0.82" />
      <rect x="220" y="122" width="236" height="8" rx="4" fill="var(--muted)" opacity="0.45" />
      <rect x="220" y="140" width="196" height="8" rx="4" fill="var(--muted)" opacity="0.35" />
      {/* Action card being zoomed & clicked */}
      <rect
        x="220"
        y="170"
        width="342"
        height="120"
        rx="10"
        fill="var(--raised)"
        stroke="var(--line)"
        stroke-width="1.25"
      />
      <rect x="240" y="192" width="118" height="10" rx="4" fill="var(--text-2)" opacity="0.7" />
      <rect x="240" y="212" width="184" height="8" rx="4" fill="var(--muted)" opacity="0.4" />
      <rect x="448" y="238" width="94" height="32" rx="7" fill="var(--ink)" />
      <rect x="468" y="250" width="54" height="8" rx="4" fill="var(--ink-text)" />
      {/* Zoom focus framing reticle + click ripple + crisp pointer */}
      <rect
        x="388"
        y="186"
        width="184"
        height="112"
        rx="10"
        fill="none"
        stroke="var(--ink)"
        stroke-width="1.5"
        stroke-dasharray="6 5"
        opacity="0.7"
      />
      <circle cx="495" cy="254" r="24" fill="none" stroke="var(--ink)" stroke-width="1.5" opacity="0.35" />
      <circle cx="495" cy="254" r="13" fill="none" stroke="var(--ink)" stroke-width="1.5" opacity="0.7" />
      <path
        d="M495 254l16 11-7 1.6 4.4 9.6-4.2 2-4.4-9.6-4.8 5.2Z"
        fill="var(--ink)"
        stroke="var(--stage-bg)"
        stroke-width="1.5"
        stroke-linejoin="round"
      />
    </svg>
  );
}

export function SelectionHandlesArt(props: ArtProps): JSX.Element {
  return (
    <svg
      class={props.class}
      width={80}
      height={56}
      viewBox="0 0 80 56"
      {...decorative}
      fill="var(--panel)"
      stroke="var(--muted)"
      stroke-width="1.5"
      stroke-linejoin="round"
    >
      <rect x="13" y="10" width="45" height="29" fill="none" />
      <rect x="10" y="7" width="6" height="6" />
      <rect x="55" y="36" width="6" height="6" />
      <path d="m35 24 15 10-7 1 4 9-4 2-4-10-4 5Z" stroke="var(--ink)" />
    </svg>
  );
}

export function StudioEmblem(props: ArtProps): JSX.Element {
  return (
    <svg
      class={props.class}
      width={64}
      height={64}
      viewBox="0 0 64 64"
      {...decorative}
      stroke-linecap="round"
      stroke-linejoin="round"
    >
      <rect x="4.5" y="4.5" width="55" height="55" rx="13" fill="var(--panel-2)" stroke="var(--line-strong)" />
      <path d="M18 6h28" stroke="var(--rim, var(--line-strong))" />
      <g transform="translate(11 10) scale(1.3125)">
        <path d="m6.5 8 9.5 17.5L25.5 8" fill="none" stroke="var(--line-strong)" stroke-width="5" />
        <circle cx="25.5" cy="8" r="4.6" fill="#e5484d" />
      </g>
    </svg>
  );
}

export function WindowOutlineArt(props: ArtProps): JSX.Element {
  return (
    <svg
      class={props.class}
      width={96}
      height={64}
      viewBox="0 0 96 64"
      {...decorative}
      fill="var(--panel)"
      stroke="var(--muted)"
      stroke-width="1.5"
      stroke-linecap="round"
    >
      <rect x="10" y="7" width="60" height="39" rx="5" />
      <path d="M10 17h60" />
      <rect x="25" y="18" width="61" height="39" rx="5" />
      <path d="M25 28h61" />
      <g fill="var(--muted)" stroke="none">
        <circle cx="32" cy="23" r="1.25" />
        <circle cx="37" cy="23" r="1.25" />
      </g>
    </svg>
  );
}
