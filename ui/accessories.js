/* Drawings of the accessories, with where each control's label sits. Our own artwork, drawn after
   the hardware; a kind with no drawing here gets a plain grid instead. Coordinates are in each
   drawing's own units: `pin` is the control on the device, `pill` the centre of its label, and
   `width` the label's width where it differs. Knob labels are wider: they also show the turns. */
const PILL = { width: 136, height: 30 };
/** Screen pixels per drawing unit. */
const ART_SCALE = 0.75;

const ACCESSORY_ART = {
  dial: {
    width: 570,
    height: 350,
    svg: `
      <defs>
        <radialGradient id="dial-cap" cx=".45" cy=".35" r=".75"><stop offset="0" stop-color="#3a3c41"/><stop offset="1" stop-color="#1b1c1f"/></radialGradient>
        <linearGradient id="dial-face" x1="0" y1="0" x2="0" y2="1"><stop offset="0" stop-color="#34363b"/><stop offset="1" stop-color="#26282c"/></linearGradient>
      </defs>
      <rect x="164" y="135" width="8" height="60" rx="3" fill="#202125"/>
      <rect x="164" y="198" width="8" height="58" rx="3" fill="#202125"/>
      <rect x="396" y="135" width="8" height="60" rx="3" fill="#202125"/>
      <rect x="396" y="198" width="8" height="58" rx="3" fill="#202125"/>
      <rect x="168" y="58" width="232" height="267" rx="20" fill="url(#dial-face)" stroke="#45484e" stroke-width="2"/>
      <rect x="173" y="63" width="72" height="64" rx="8" fill="#1c1d20"/>
      <rect x="248" y="63" width="72" height="64" rx="4" fill="#1c1d20"/>
      <rect x="323" y="63" width="72" height="64" rx="8" fill="#1c1d20"/>
      <rect x="274" y="72" width="20" height="3" rx="1.5" fill="#55585e"/>
      <circle cx="284" cy="250" r="68" fill="#16171a"/>
      <circle cx="284" cy="250" r="66" fill="none" stroke="#3b3e44" stroke-width="5" stroke-dasharray="1.6 1.6"/>
      <circle cx="284" cy="250" r="60" fill="url(#dial-cap)"/>
      <circle cx="284" cy="212" r="12" fill="#141518"/>`,
    places: {
      dial1: { pin: [209, 80], pill: [135, 28] },
      dial2: { pin: [284, 80], pill: [284, 28] },
      dial3: { pin: [359, 80], pill: [433, 28] },
      dial4: { pin: [168, 165], pill: [82, 165] },
      dial5: { pin: [168, 227], pill: [82, 227] },
      dial6: { pin: [400, 165], pill: [486, 165] },
      dial7: { pin: [400, 227], pill: [486, 227] },
      dial_knob: { pin: [284, 190], pill: [284, 150], width: 176 },
    },
  },
  vibekey: {
    width: 320,
    height: 380,
    svg: `
      <defs>
        <radialGradient id="vibe-cap" cx=".45" cy=".4" r=".7"><stop offset="0" stop-color="#ffffff"/><stop offset="1" stop-color="#dcdde1"/></radialGradient>
        <linearGradient id="vibe-body" x1="0" y1="0" x2="1" y2="0"><stop offset="0" stop-color="#e2e3e6"/><stop offset=".5" stop-color="#f2f3f5"/><stop offset="1" stop-color="#dfe0e3"/></linearGradient>
      </defs>
      <rect x="12" y="12" width="88" height="358" rx="20" fill="url(#vibe-body)" stroke="#c6c8cd" stroke-width="2"/>
      ${[0, 1].map((row) => [0, 1, 2, 3, 4, 5].map((i) => `<rect x="${29 + i * 9}" y="${34 + row * 15}" width="5" height="11" rx="2.5" fill="#55585e"/>`).join('')).join('')}
      <circle cx="56" cy="108" r="38" fill="none" stroke="#f1d27e" stroke-width="3" opacity=".55"/>
      <circle cx="56" cy="108" r="34" fill="url(#vibe-cap)" stroke="#cfd1d5"/>
      ${[45, 135, 225, 315].map((a) => `<line x1="${56 + 22 * Math.cos(a * Math.PI / 180)}" y1="${108 + 22 * Math.sin(a * Math.PI / 180)}" x2="${56 + 27 * Math.cos(a * Math.PI / 180)}" y2="${108 + 27 * Math.sin(a * Math.PI / 180)}" stroke="#a9acb2" stroke-width="2" stroke-linecap="round"/>`).join('')}
      ${[200, 258, 316].map((y) => `<rect x="26" y="${y - 27}" width="60" height="54" rx="6" fill="#eceef0" stroke="#d6d8dc"/><circle cx="56" cy="${y}" r="18" fill="#f8f9fa" stroke="#c9cbd0"/>`).join('')}
      <g fill="none" stroke="#6b6f76" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
        <rect x="52" y="190" width="8" height="13" rx="4"/><path d="M48 199a8 8 0 0 0 16 0M56 207v4"/>
        <path d="M50 258l4.5 4.5L63 253"/>
        <path d="M51 311l10 10M61 311l-10 10"/>
      </g>`,
    places: {
      vibekey_knob: { pin: [94, 108], pill: [218, 108], width: 180 },
      vibekey1: { pin: [86, 200], pill: [218, 200], width: 180 },
      vibekey2: { pin: [86, 258], pill: [218, 258], width: 180 },
      vibekey3: { pin: [86, 316], pill: [218, 316], width: 180 },
    },
  },
};
