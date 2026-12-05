import { Button } from "@oxtrail/ui/components/button";
import { NativeSelect, NativeSelectOption } from "@oxtrail/ui/components/native-select";
import { Textarea } from "@oxtrail/ui/components/textarea";
import { Tooltip, TooltipContent, TooltipTrigger } from "@oxtrail/ui/components/tooltip";
import { useParams } from "@tanstack/react-router";
import { CircleAlert } from "lucide-react";
import {
  type FormEvent,
  type ReactNode,
  createContext,
  use,
  useEffect,
  useId,
  useState,
  useSyncExternalStore,
} from "react";
import { usePlotArea, useXAxisScale } from "recharts";

import { Labelled } from "@/components/field";
import {
  type Annotation,
  type AnnotationField,
  type AnnotationScope,
  type ChartPlace,
  type Interval,
  type Placement,
  bucketTime,
  chartAnnotationBody,
  chartRange,
  fieldOf,
  formatUtc,
  markerLabel,
  placeAnnotations,
  scopeChoices,
} from "@/lib/annotations";
import { ApiError, api } from "@/lib/api";

const Place = createContext<ChartPlace>({});

/** Tells the charts inside which saved insight and dashboard they draw; without it they are the project's. */
export function AnnotationsPlace({ place, children }: { place: ChartPlace; children: ReactNode }) {
  return <Place value={place}>{children}</Place>;
}

let version = 0;
const listeners = new Set<() => void>();
const requests = new Map<string, Promise<Annotation[]>>();

/** Drops what the charts read, so each reads its annotations again; call it after a write. */
export function annotationsChanged() {
  requests.clear();
  version += 1;
  for (const listener of listeners) listener();
}

function subscribe(listener: () => void) {
  listeners.add(listener);
  return () => listeners.delete(listener);
}

/** The annotations shown in `[from, to)`, read once per range however many charts ask. */
function useAnnotations(project: string | undefined, range: { from: number; to: number } | null) {
  const current = useSyncExternalStore(subscribe, () => version);
  const key = project && range ? `${project}|${range.from}|${range.to}|${current}` : "";
  const [read, setRead] = useState<{ key: string; annotations: Annotation[] }>();
  useEffect(() => {
    if (!key || !project || !range) return;
    let live = true;
    let request = requests.get(key);
    if (!request) {
      request = api
        .annotations(project, {
          date_from: new Date(range.from).toISOString(),
          date_to: new Date(range.to).toISOString(),
          hidden_in_user_interface: "false",
          limit: "1000",
        })
        .then((page) => page.results)
        .catch(() => {
          requests.delete(key);
          return [];
        });
      requests.set(key, request);
    }
    void request.then((annotations) => {
      if (live) setRead({ key, annotations });
    });
    return () => {
      live = false;
    };
  }, [key, project, range?.from, range?.to]);
  return read?.annotations ?? [];
}

/**
 * Markers for the annotations of a recharts chart whose x-axis categories are `labels`, one per bucket of
 * `days`; each shows its text on hover and on keyboard focus.
 */
export function ChartAnnotations({
  days,
  labels,
  interval,
}: {
  days: readonly string[];
  labels: readonly string[];
  interval: Interval;
}) {
  const place = use(Place);
  const { projectId } = useParams({ strict: false });
  const annotations = useAnnotations(projectId, chartRange(days, interval));
  const scale = useXAxisScale();
  const plot = usePlotArea();
  if (!scale || !plot) return null;
  const x = (index: number) =>
    scale(labels[index], { position: "middle" }) ?? scale(index, { position: "middle" });
  const placed = placeAnnotations(annotations, days, interval, place).flatMap((placement) => {
    const low = Math.floor(placement.index);
    const [from, to] = [x(low), x(Math.ceil(placement.index))];
    if (from === undefined || to === undefined) return [];
    return [{ placement, left: from + (placement.index - low) * (to - from) }];
  });
  const size = 28;
  return (
    <g className="annotations">
      {placed.map(({ placement, left }) => (
        <foreignObject
          key={placement.at}
          x={left - size / 2}
          y={plot.y + plot.height - size / 2}
          width={size}
          height={size}
        >
          <Marker placement={placement} interval={interval} />
        </foreignObject>
      ))}
    </g>
  );
}

function Marker({ placement, interval }: { placement: Placement; interval: Interval }) {
  const { annotations } = placement;
  const single = annotations.length === 1 ? annotations[0] : undefined;
  return (
    <div className="flex size-full items-center justify-center">
      <Tooltip>
        <TooltipTrigger
          delay={100}
          closeOnClick={false}
          aria-label={markerLabel(placement, interval)}
          data-annotation-marker=""
          className="flex size-5 items-center justify-center rounded-full bg-primary text-[0.65rem] leading-none font-semibold text-primary-foreground ring-2 ring-background outline-none focus-visible:ring-ring"
        >
          {single?.emoji ?? annotations.length}
        </TooltipTrigger>
        <TooltipContent className="flex-col items-start gap-1 text-left">
          <p className="font-medium">{formatUtc(placement.at, interval)}</p>
          <ul className="grid gap-1">
            {annotations.map((annotation) => (
              <li key={annotation.id} className="whitespace-pre-wrap">
                {annotation.emoji ? `${annotation.emoji} ` : ""}
                {annotation.content?.trim() || "(no text)"}
                {annotation.created_by ? (
                  <span className="opacity-70"> · {annotation.created_by.first_name}</span>
                ) : null}
              </li>
            ))}
          </ul>
        </TooltipContent>
      </Tooltip>
    </div>
  );
}

type Errors = Partial<Record<AnnotationField, string>>;

/** "Add annotation" under a chart: a note at one of its buckets, in a scope its place allows. */
export function AnnotateChart({
  days,
  labels,
  interval,
  at,
  onClose,
}: {
  days: readonly string[];
  labels: readonly string[];
  interval: Interval;
  /** The bucket a click on the chart picked; opens the form there. */
  at?: number;
  onClose?: () => void;
}) {
  const place = use(Place);
  const { projectId } = useParams({ strict: false });
  const id = useId();
  const choices = scopeChoices(place);
  const [open, setOpen] = useState(false);
  const [bucket, setBucket] = useState(String(days.length - 1));
  const [content, setContent] = useState("");
  const [scope, setScope] = useState<AnnotationScope>("project");
  const [errors, setErrors] = useState<Errors>({});
  const [busy, setBusy] = useState(false);
  const [status, setStatus] = useState("");
  const [picked, setPicked] = useState<number>();

  if (at !== undefined && at !== picked) {
    setPicked(at);
    setBucket(String(at));
    setOpen(true);
    setStatus("");
  }
  if (!projectId || days.length === 0) return null;

  function close() {
    setOpen(false);
    setErrors({});
    setPicked(undefined);
    onClose?.();
  }

  async function save(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    if (!projectId) return;
    const time = bucketTime(days[Number(bucket)] ?? days[days.length - 1] ?? "");
    setBusy(true);
    setErrors({});
    try {
      await api.createAnnotation(projectId, chartAnnotationBody(content, time, scope, place));
      setContent("");
      close();
      setStatus(`Annotation added on ${formatUtc(time, interval)}.`);
      annotationsChanged();
    } catch (error) {
      if (error instanceof ApiError) setErrors({ [fieldOf(error.attr)]: error.message });
      else setErrors({ form: "Oxtrail can't be reached. Check your connection and try again." });
    } finally {
      setBusy(false);
    }
  }

  return (
    <div className="grid gap-2">
      {open ? (
        <form
          onSubmit={(event) => void save(event)}
          aria-label="Add annotation"
          className="grid gap-3 rounded-lg border p-3"
        >
          <div className="grid gap-3 sm:grid-cols-[auto_auto_1fr]">
            <Labelled id={`${id}-date`} label="Date" error={errors.date}>
              {(described) => (
                <NativeSelect
                  id={`${id}-date`}
                  value={bucket}
                  onChange={(change) => setBucket(change.target.value)}
                  {...described}
                >
                  {labels.map((label, index) => (
                    <NativeSelectOption key={days[index] ?? index} value={String(index)}>
                      {label}
                    </NativeSelectOption>
                  ))}
                </NativeSelect>
              )}
            </Labelled>
            <Labelled id={`${id}-scope`} label="Shows on" error={errors.scope}>
              {(described) => (
                <NativeSelect
                  id={`${id}-scope`}
                  value={scope}
                  onChange={(change) => setScope(change.target.value as AnnotationScope)}
                  {...described}
                >
                  {choices.map(([value, label]) => (
                    <NativeSelectOption key={value} value={value}>
                      {label}
                    </NativeSelectOption>
                  ))}
                </NativeSelect>
              )}
            </Labelled>
            <Labelled id={`${id}-content`} label="Note" error={errors.content}>
              {(described) => (
                <Textarea
                  id={`${id}-content`}
                  value={content}
                  onChange={(change) => setContent(change.target.value)}
                  rows={1}
                  className="min-h-8"
                  {...described}
                />
              )}
            </Labelled>
          </div>
          {errors.form ? (
            <p role="alert" className="flex items-center gap-1 text-sm text-destructive">
              <CircleAlert aria-hidden className="size-4 shrink-0" />
              {errors.form}
            </p>
          ) : null}
          <div className="flex gap-2">
            <Button type="submit" size="sm" disabled={busy}>
              Save annotation
            </Button>
            <Button type="button" size="sm" variant="outline" onClick={close}>
              Cancel
            </Button>
          </div>
        </form>
      ) : (
        <div>
          <Button
            type="button"
            size="sm"
            variant="ghost"
            onClick={() => {
              setOpen(true);
              setStatus("");
            }}
          >
            Add annotation
          </Button>
        </div>
      )}
      <p role="status" className="text-sm text-muted-foreground">
        {status}
      </p>
    </div>
  );
}
