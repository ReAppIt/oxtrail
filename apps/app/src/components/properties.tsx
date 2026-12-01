import { formatValue } from "@/lib/format";

/** Every property, sorted by name. */
export function Properties({ properties }: { properties: Record<string, unknown> }) {
  const entries = Object.entries(properties).sort(([a], [b]) => a.localeCompare(b));
  if (entries.length === 0) {
    return <p className="text-sm text-muted-foreground">No properties.</p>;
  }
  return (
    <dl className="grid grid-cols-[minmax(8rem,max-content)_1fr] gap-x-4 gap-y-1 text-xs">
      {entries.map(([name, value]) => (
        <div key={name} className="contents">
          <dt className="font-mono text-muted-foreground">{name}</dt>
          <dd className="font-mono break-all">{formatValue(value)}</dd>
        </div>
      ))}
    </dl>
  );
}
