import {
  type ChartConfig,
  ChartContainer,
  ChartLegend,
  ChartLegendContent,
  ChartTooltip,
  ChartTooltipContent,
} from "@oxtrail/ui/components/chart";
import { CartesianGrid, Line, LineChart, XAxis, YAxis } from "recharts";

import type { TrendsRow } from "@/lib/api";

/** The validated categorical order (dataviz reference palette), light and dark; never cycled. */
const SERIES_COLORS = [
  { light: "#257de0", dark: "#338ced" },
  { light: "#f47230", dark: "#e76624" },
  { light: "#00b894", dark: "#00a888" },
  { light: "#f2a600", dark: "#d28e05" },
  { light: "#ee7fac", dark: "#e24d8b" },
  { light: "#008a17", dark: "#0aac23" },
  { light: "#6a4ce2", dark: "#9887ef" },
  { light: "#ec4647", dark: "#eb6263" },
];

/** The most lines one chart draws; the table holds every row. */
export const MAX_LINES = SERIES_COLORS.length;

const numberFormat = new Intl.NumberFormat();

export function TrendsChart({ rows, names }: { rows: TrendsRow[]; names: string[] }) {
  const shown = rows.slice(0, MAX_LINES);
  const config: ChartConfig = Object.fromEntries(
    shown.map((_, index) => [`s${index}`, { label: names[index], theme: SERIES_COLORS[index] }]),
  );
  const labels = shown[0]?.labels ?? [];
  const points = labels.map((label, at) => ({
    label,
    ...Object.fromEntries(shown.map((row, index) => [`s${index}`, row.data[at] ?? 0])),
  }));
  const dots = labels.length <= 31;
  const top = Math.max(1, ...shown.flatMap((row) => row.data));

  return (
    <ChartContainer config={config} className="aspect-auto h-72 w-full">
      <LineChart data={points} margin={{ top: 8, right: 16, bottom: 0, left: 0 }}>
        <CartesianGrid vertical={false} />
        <XAxis dataKey="label" tickLine={false} axisLine={false} minTickGap={24} />
        <YAxis
          width={48}
          tickLine={false}
          axisLine={false}
          allowDecimals={false}
          domain={top < 4 ? [0, Math.ceil(top)] : [0, "auto"]}
          tickCount={top < 4 ? Math.ceil(top) + 1 : 5}
          tickFormatter={(value: number) => numberFormat.format(value)}
        />
        <ChartTooltip content={<ChartTooltipContent indicator="line" />} />
        {shown.length > 1 ? <ChartLegend content={<ChartLegendContent />} /> : null}
        {shown.map((_, index) => (
          <Line
            key={index}
            dataKey={`s${index}`}
            type="linear"
            stroke={`var(--color-s${index})`}
            strokeWidth={2}
            dot={dots ? { r: 4, strokeWidth: 2, fill: "var(--background)" } : false}
            activeDot={{ r: 5 }}
            isAnimationActive={false}
          />
        ))}
      </LineChart>
    </ChartContainer>
  );
}
