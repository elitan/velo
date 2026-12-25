/** The Kvist mark: one parent commit point, two branches leaving it. */
export function KvistMark({ className }: { className?: string }) {
  return (
    <svg viewBox="0 0 24 24" fill="none" className={className} aria-hidden="true">
      <path
        d="M12 19.5C12 13 5 13.5 5 5.5M12 19.5C12 13 19 13.5 19 5.5"
        stroke="currentColor"
        strokeWidth="2"
        strokeLinecap="round"
      />
      <circle cx="12" cy="19.5" r="2.5" fill="currentColor" />
      <circle cx="5" cy="4.5" r="2.5" fill="currentColor" />
      <circle cx="19" cy="4.5" r="2.5" className="fill-live" />
    </svg>
  );
}
