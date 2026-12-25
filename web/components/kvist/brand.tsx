/** The Kvist mark: a vertical main trunk branching up and down to form a K. */
export function KvistMark({ className }: { className?: string }) {
  return (
    <svg viewBox="0 0 24 24" fill="none" className={className} aria-hidden="true">
      <path
        d="M5.5 4.5V19.5M5.5 12C10.5 12 12.5 9 18.5 4.5M5.5 12C10.5 12 12.5 15 18.5 19.5"
        stroke="currentColor"
        strokeWidth="2.1"
        strokeLinecap="round"
        strokeLinejoin="round"
      />
      <circle cx="5.5" cy="4.5" r="2.25" fill="currentColor" />
      <circle cx="5.5" cy="19.5" r="2.25" fill="currentColor" />
      <circle cx="18.5" cy="4.5" r="2.5" className="fill-live" />
      <circle cx="18.5" cy="19.5" r="2.25" fill="currentColor" />
    </svg>
  );
}
