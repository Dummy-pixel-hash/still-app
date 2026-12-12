const paths = {
  search: "M17.5 10.5a7 7 0 1 1-14 0 7 7 0 0 1 14 0ZM16 16l5 5",
  agents: "M6 4h12a3 3 0 0 1 3 3v8a3 3 0 0 1-3 3H9l-6 3V7a3 3 0 0 1 3-3ZM8 9h8m-8 4h5",
  settings: "M4 7h3m5 0h8M4 17h8m5 0h3M12 7a2.5 2.5 0 1 1-5 0 2.5 2.5 0 0 1 5 0Zm5 10a2.5 2.5 0 1 1-5 0 2.5 2.5 0 0 1 5 0Z",
  plus: "M5 12h14M12 5v14",
  more: "M5 12h.1M12 12h.1M19 12h.1",
  terminal: "M4 5h16q2 0 2 2v10q0 2-2 2H4q-2 0-2-2V7q0-2 2-2ZM7 10l2.5 2L7 14m6 0h4",
  folder: "M4 5h5l3 3h8q2 0 2 2v8q0 2-2 2H4q-2 0-2-2V7q0-2 2-2Z",
  sort: "M4 6h16M4 12h11M4 18h6",
  keyboard: "M4 5h16q2 0 2 2v10q0 2-2 2H4q-2 0-2-2V7q0-2 2-2ZM6 9h.2m3.7 0h.2m3.7 0h.2m3.7 0h.2M8 15h8",
  appearance: "M21 12a9 9 0 1 1-18 0 9 9 0 0 1 18 0ZM12 3v18",
}

export default function WorkspaceIcon({ name }: { name: keyof typeof paths }) {
  return (
    <svg width="18" height="18" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeLinecap="round" strokeLinejoin="round" strokeWidth={name === "more" ? 3 : 1.7} aria-hidden="true" className="shrink-0">
      <path d={paths[name]} />
    </svg>
  )
}
