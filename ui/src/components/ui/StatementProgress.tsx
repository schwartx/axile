export function StatementProgress({ label, done = 0, total = 0, flowing = false }: { label: string; done?: number; total?: number; flowing?: boolean }) {
  return <div role="progressbar" aria-label={label} aria-valuemin={0} aria-valuemax={total || undefined} aria-valuenow={total ? done : undefined}
    className="h-1 overflow-hidden rounded-full bg-fill">
    {total > 0
      ? <div key="counted" className={`h-full rounded-full bg-accent transition-[width] motion-reduce:transition-none ${flowing ? 'progress-flow duration-300 ease-linear' : 'duration-200'}`} style={{ width: `${100 * done / total}%` }} />
      : <div className="h-full w-1/3 rounded-full bg-accent motion-safe:animate-[statement-pending_1.2s_ease-in-out_infinite_alternate] motion-reduce:mx-auto" />}
  </div>
}
