import {
  type ChartConfig,
  ChartContainer,
  ChartLegend,
  ChartLegendContent,
  ChartTooltip,
  ChartTooltipContent,
} from "@oxtrail/ui/components/chart";
import { Bar, BarChart, CartesianGrid, XAxis, YAxis } from "recharts";

import { MAX_LINES, SERIES_COLORS } from "@/components/trends-chart";
import type { StickinessRow } from "@/lib/api";
import { stickinessPoints } from "@/lib/stickiness";

const numberFormat = new Intl.NumberFormat();

/** Bars per number of intervals, one per series and period; the first [`MAX_LINES`] rows. */
export function StickinessChart({ rows, names }: { rows: StickinessRow[]; names: string[] }) {
  const shown = rows.slice(0, MAX_LINES);
  const config: ChartConfig = Object.fromEntries(
    shown.map((_, index) => [`s${index}`, { label: names[index], theme: SERIES_COLORS[index] }]),
  );
  return (
    <ChartContainer config={config} className="aspect-auto h-72 w-full">
      <BarChart data={stickinessPoints(shown)} margin={{ top: 8, right: 16, bottom: 0, left: 0 }}>
        <CartesianGrid vertical={false} />
        <XAxis dataKey="label" tickLine={false} axisLine={false} minTickGap={16} />
        <YAxis
          width={48}
          tickLine={false}
          axisLine={false}
          allowDecimals={false}
          tickFormatter={(value: number) => numberFormat.format(value)}
        />
        <ChartTooltip content={<ChartTooltipContent />} />
        {shown.length > 1 ? <ChartLegend content={<ChartLegendContent />} /> : null}
        {shown.map((_, index) => (
          <Bar
            key={index}
            dataKey={`s${index}`}
            fill={`var(--color-s${index})`}
            radius={[4, 4, 0, 0]}
            isAnimationActive={false}
          />
        ))}
      </BarChart>
    </ChartContainer>
  );
}
