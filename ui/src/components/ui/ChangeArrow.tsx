export function ChangeArrow({ before, after }: { before: number | null; after: number | null }) {
  if (before == null || after == null || before === after) return '→'

  const increased = after > before
  return <span role="img" aria-label={increased ? '增加' : '减少'}
    className={`align-middle text-[11px] [-webkit-text-stroke:0.75px_currentColor] ${increased ? 'text-(--color-up)' : 'text-(--color-down)'}`}>
    {increased ? '⤴' : '⤵'}
  </span>
}
