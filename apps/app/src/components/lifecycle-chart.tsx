import {
  type ChartConfig,
  ChartContainer,
  ChartLegend,
  ChartLegendContent,
  ChartTooltip,
  ChartTooltipContent,
} from "@oxtrail/ui/components/chart";
import { Bar, BarChart, CartesianGrid, ReferenceLine, XAxis, YAxis } from "recharts";

import { SERIES_COLORS } from "@/components/trends-chart";
import type { LifecycleRow } from "@/lib/api";
import { type Status, lifecyclePoints, statusLabel } from "@/lib/lifecycle";

/** Each status' colour from the categorical palette: green, blue, violet and red. */
export const STATUS_COLORS: Record<Status, (typeof SERIES_COLORS)[number]> = {
  new: SERIES_COLORS[2],
  returning: SERIES_COLORS[0],
  resurrecting: SERIES_COLORS[6],
  dormant: SERIES_COLORS[7],
};

const numberFormat = new Intl.NumberFormat();

/** Stacked bars per period: new, returning and resurrecting above the axis, dormant below it. */
export function LifecycleChart({ rows, shown }: { rows: LifecycleRow[]; shown: Status[] }) {
  const config: ChartConfig = Object.fromEntries(
    shown.map((status) => [status, { label: statusLabel(status), theme: STATUS_COLORS[status] }]),
  );
  const points = lifecyclePoints(rows, shown);
  return (
    <ChartContainer config={config} className="aspect-auto h-72 w-full">
      <BarChart data={points} stackOffset="sign" margin={{ top: 8, right: 16, bottom: 0, left: 0 }}>
        <CartesianGrid vertical={false} />
        <XAxis dataKey="label" tickLine={false} axisLine={false} minTickGap={24} />
        <YAxis
          width={48}
          tickLine={false}
          axisLine={false}
          allowDecimals={false}
          tickFormatter={(value: number) => numberFormat.format(value)}
        />
        <ReferenceLine y={0} stroke="var(--border)" />
        <ChartTooltip content={<ChartTooltipContent />} />
        <ChartLegend content={<ChartLegendContent />} />
        {shown.map((status) => (
          <Bar
            key={status}
            dataKey={status}
            stackId="statuses"
            fill={`var(--color-${status})`}
            isAnimationActive={false}
          />
        ))}
      </BarChart>
    </ChartContainer>
  );
}
