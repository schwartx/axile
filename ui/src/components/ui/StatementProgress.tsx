export function StatementProgress({ label, done, total }: { label: string; done: number; total: number }) {
  return <div role="progressbar" aria-label={label} aria-valuemin={0} aria-valuemax={total} aria-valuenow={done}
    className="h-1 overflow-hidden rounded-full bg-fill">
    <div className="h-full rounded-full bg-accent transition-[width] duration-200 motion-reduce:transition-none" style={{ width: `${100 * done / total}%` }} />
  </div>
}
