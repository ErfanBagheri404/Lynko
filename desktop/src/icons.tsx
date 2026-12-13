// Lynko icons — one consistent stroke, drawn for this app.
// 20x20 grid, stroke 1.6, round joins.

// Same stair mark as the launcher/app icon, so the product reads as one thing.
export const Mark = () => (
  <svg width="22" height="22" viewBox="0 0 24 24" fill="none" aria-hidden="true">
    <rect x="0.5" y="0.5" width="23" height="23" rx="6.5" fill="#0A0B0D" stroke="rgba(255,255,255,0.12)" />
    <g transform="translate(5.04 5.04) scale(0.054375)" fill="#ffb454">
      <path d="M160,256 L96,256 L96,160 L0,160 L0,96 L160,96 Z M256,256 L192,256 L192,64 L0,64 L0,0 L256,0 Z M64,256 L0,256 L0,192 L64,192 Z" />
    </g>
  </svg>
);

const ic = (path: React.ReactNode) => () => (
  <svg width="20" height="20" viewBox="0 0 24 24" fill="none" stroke="currentColor"
    strokeWidth="1.6" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
    {path}
  </svg>
);

export const IconDevices = ic(
  <>
    <rect x="7" y="2.5" width="10" height="19" rx="2.5" />
    <path d="M10.5 18.5h3" />
  </>
);

export const IconScreen = ic(
  <>
    <rect x="2.5" y="4" width="19" height="12.5" rx="2" />
    <path d="M9 20.5h6M12 16.5v4" />
  </>
);

export const IconClip = ic(
  <>
    <rect x="8" y="3" width="12" height="13" rx="2" />
    <path d="M16 18v2a2 2 0 0 1-2 2H6a2 2 0 0 1-2-2V9a2 2 0 0 1 2-2h2" />
  </>
);

export const IconFiles = ic(
  <>
    <path d="M12 3v12" />
    <path d="M7 10l5 5 5-5" />
    <path d="M4 19.5h16" />
  </>
);

export const IconMessages = ic(
  <>
    <path d="M3.5 6.5A2.5 2.5 0 0 1 6 4h12a2.5 2.5 0 0 1 2.5 2.5v8A2.5 2.5 0 0 1 18 17H8.5L4 20.5V6.5Z" />
    <path d="M8 10h8M8 13h5" />
  </>
);

export const IconNotes = ic(
  <>
    <path d="M6 9V4.5a1.5 1.5 0 0 1 1.5-1.5h9L21 7v12.5a1.5 1.5 0 0 1-1.5 1.5h-9" />
    <path d="M15 3v5h6" />
    <path d="M2.5 13.5h9M2.5 17h9M2.5 20.5h6" />
  </>
);

export const IconAudio = ic(
  <>
    <path d="M4 10v4" />
    <path d="M8 7v10" />
    <path d="M12 9v6" />
    <path d="M16 5v14" />
    <path d="M20 10v4" />
  </>
);

export const IconSettings = ic(
  <>
    <circle cx="12" cy="12" r="3" />
    <path d="M12 2.5v3M12 18.5v3M2.5 12h3M18.5 12h3M5.3 5.3l2.1 2.1M16.6 16.6l2.1 2.1M18.7 5.3l-2.1 2.1M7.4 16.6l-2.1 2.1" />
  </>
);

export const IconPair = ic(
  <>
    <circle cx="8" cy="12" r="3.5" />
    <circle cx="16" cy="12" r="3.5" />
    <path d="M11.5 12h1" />
  </>
);

export const IconBattery = ic(
  <>
    <rect x="2.5" y="8" width="16" height="8" rx="2" />
    <path d="M21.5 10.5v3" />
    <rect x="4.5" y="10" width="7" height="4" rx="1" fill="currentColor" stroke="none" />
  </>
);

export const IconBolt = ic(
  <>
    <path d="M13 2.5L5 13.5h6L11 21.5l8-11h-6z" />
  </>
);

export const IconRefresh = ic(
  <>
    <path d="M20 12a8 8 0 1 1-2.3-5.6" />
    <path d="M20 3.5V8h-4.5" />
  </>
);

export const IconMic = ic(
  <>
    <rect x="9" y="2.5" width="6" height="11" rx="3" />
    <path d="M5.5 11.5a6.5 6.5 0 0 0 13 0" />
    <path d="M12 18v3.5" />
  </>
);

export const IconSend = ic(
  <>
    <path d="M3.5 12L20 4l-4 16-4.5-6.5z" />
    <path d="M11.5 13.5L20 4" />
  </>
);

/* --- screen rail controls --- */

export const IconPlay = ic(
  <path d="M7.5 4.8L19 12 7.5 19.2z" />
);

export const IconStop = ic(
  <rect x="6" y="6" width="12" height="12" rx="1" />
);

export const IconBack = ic(
  <>
    <path d="M19 12H5.5" />
    <path d="M11.5 5.5L5 12l6.5 6.5" />
  </>
);

export const IconHome = ic(
  <>
    <path d="M4 11.5L12 4l8 7.5" />
    <path d="M6.5 10v10h11V10" />
  </>
);

export const IconRecents = ic(
  <>
    <rect x="3.5" y="3.5" width="10" height="10" rx="2" />
    <rect x="8.5" y="8.5" width="12" height="12" rx="2" />
  </>
);

export const IconRotate = ic(
  <>
    <path d="M21.5 4v5.5H16" />
    <path d="M20 15.5a8.5 8.5 0 1 1-2-8.7l3.5 2.7" />
  </>
);

export const IconExpand = ic(
  <>
    <path d="M4 9.5V4h5.5" />
    <path d="M20 14.5V20h-5.5" />
    <path d="M14.5 4H20v5.5" />
    <path d="M9.5 20H4v-5.5" />
  </>
);

/* Samsung Flow parity rail controls */

export const IconCamera = ic(
  <>
    <path d="M3 8.5h3l1.5-2.5h8L17 8.5h3a1.5 1.5 0 0 1 1.5 1.5v8A1.5 1.5 0 0 1 20 19.5H4A1.5 1.5 0 0 1 2.5 18v-8A1.5 1.5 0 0 1 4 8.5" />
    <circle cx="12" cy="13.5" r="3.5" />
  </>
);

export const IconBell = ic(
  <>
    <path d="M6 9a6 6 0 0 1 12 0c0 4.5 1.5 6 1.5 6h-15S6 13.5 6 9" />
    <path d="M10 18.5a2 2 0 0 0 4 0" />
  </>
);

export const IconBellOff = ic(
  <>
    <path d="M8.2 5.6A6 6 0 0 1 18 9c0 4.5 1.5 6 1.5 6h-11" />
    <path d="M6 9v6H4.5S6 13.5 6 9" />
    <path d="M10 18.5a2 2 0 0 0 4 0" />
    <path d="M3.5 3.5l17 17" />
  </>
);

export const IconPin = ic(
  <>
    <path d="M12 3l2.4 5.3 5.6.6-4.2 3.9 1.2 5.7L12 15.9l-5 2.6 1.2-5.7L4 8.9l5.6-.6z" />
  </>
);
