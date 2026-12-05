import {
  type ChartConfig,
  ChartContainer,
  ChartLegend,
  ChartLegendContent,
  ChartTooltip,
  ChartTooltipContent,
} from "@oxtrail/ui/components/chart";
import { useState } from "react";
import { CartesianGrid, Line, LineChart, XAxis, YAxis } from "recharts";

import { AnnotateChart, ChartAnnotations } from "@/components/annotations";
import type { Interval } from "@/lib/annotations";
import type { TrendsRow } from "@/lib/api";

/** The validated categorical order (dataviz reference palette), light and dark; never cycled. */
export const SERIES_COLORS = [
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

/** With `interval`, the chart shows the annotations of its range and can add one. */
export function TrendsChart({
  rows,
  names,
  interval,
}: {
  rows: TrendsRow[];
  names: string[];
  interval?: Interval;
}) {
  const [picked, setPicked] = useState<number>();
  const shown = rows.slice(0, MAX_LINES);
  const config: ChartConfig = Object.fromEntries(
    shown.map((_, index) => [`s${index}`, { label: names[index], theme: SERIES_COLORS[index] }]),
  );
  const labels = shown[0]?.labels ?? [];
  const days = shown[0]?.days ?? [];
  // A formula's null (not a finite number) stays null, a gap in its line.
  const points = labels.map((label, at) => ({
    label,
    ...Object.fromEntries(
      shown.map((row, index) => [`s${index}`, row.data?.[at] === undefined ? 0 : row.data[at]]),
    ),
  }));
  const dots = labels.length <= 31;
  const values = shown.flatMap((row) => row.data ?? []).filter((value) => value !== null);
  const top = Math.max(1, ...values);
  const bottom = Math.min(0, ...values);
  // Few whole counts get one tick each; formulas can go below zero or between whole numbers.
  const few = bottom === 0 && top < 4 && values.every(Number.isInteger);

  const chart = (
    <ChartContainer config={config} className="aspect-auto h-72 w-full">
      <LineChart
        data={points}
        margin={{ top: interval ? 30 : 8, right: 16, bottom: 0, left: 0 }}
        onClick={(state) => {
          const index = state.activeIndex === null ? NaN : Number(state.activeIndex);
          if (interval && Number.isInteger(index) && index >= 0) setPicked(index);
        }}
      >
        <CartesianGrid vertical={false} />
        <XAxis dataKey="label" tickLine={false} axisLine={false} minTickGap={24} />
        <YAxis
          width={48}
          tickLine={false}
          axisLine={false}
          allowDecimals={!values.every(Number.isInteger)}
          domain={few ? [0, Math.ceil(top)] : [bottom < 0 ? "auto" : 0, "auto"]}
          tickCount={few ? Math.ceil(top) + 1 : 5}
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
        {interval ? <ChartAnnotations days={days} labels={labels} interval={interval} /> : null}
      </LineChart>
    </ChartContainer>
  );
  if (!interval) return chart;
  return (
    <div className="grid gap-2">
      {chart}
      <AnnotateChart
        days={days}
        labels={labels}
        interval={interval}
        at={picked}
        onClose={() => setPicked(undefined)}
      />
    </div>
  );
}
