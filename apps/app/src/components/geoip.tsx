import type { GeoipDatabase } from "@/lib/api";

/** The credit a free database's licence asks for where its results show; nothing for other databases. */
export function GeoipAttribution({ database }: { database: GeoipDatabase | null }) {
  const name = `${database?.database_type ?? ""} ${database?.description ?? ""}`;
  if (/geolite/i.test(name)) {
    return (
      <p className="text-xs text-muted-foreground">
        This product includes GeoLite Data created by MaxMind, available from{" "}
        <a
          href="https://www.maxmind.com"
          target="_blank"
          rel="noreferrer"
          className="underline underline-offset-4"
        >
          maxmind.com
        </a>
        .
      </p>
    );
  }
  if (/db-?ip/i.test(name)) {
    return (
      <p className="text-xs text-muted-foreground">
        <a
          href="https://db-ip.com"
          target="_blank"
          rel="noreferrer"
          className="underline underline-offset-4"
        >
          IP Geolocation by DB-IP
        </a>
      </p>
    );
  }
  return null;
}
