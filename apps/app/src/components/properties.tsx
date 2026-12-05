import { useParams } from "@tanstack/react-router";
import { useEffect, useSyncExternalStore } from "react";

import { api } from "@/lib/api";
import { formatValue } from "@/lib/format";
import {
  labelsVersion,
  propertyName,
  rememberQuestionLabels,
  subscribeToLabels,
  wantsQuestionLabels,
} from "@/lib/property-names";

/** Every property, sorted by name; a survey answer shows its question above its key. */
export function Properties({ properties }: { properties: Record<string, unknown> }) {
  const entries = Object.entries(properties).sort(([a], [b]) => a.localeCompare(b));
  useQuestionLabels(entries.map(([name]) => name));
  if (entries.length === 0) {
    return <p className="text-sm text-muted-foreground">No properties.</p>;
  }
  return (
    <dl className="grid grid-cols-[minmax(8rem,max-content)_1fr] gap-x-4 gap-y-1 text-xs">
      {entries.map(([name, value]) => {
        const label = propertyName(name);
        return (
          <div key={name} className="contents">
            <dt className="font-mono text-muted-foreground">
              {label === name ? (
                name
              ) : (
                <>
                  <span className="block font-sans text-foreground">{label}</span>
                  {name}
                </>
              )}
            </dt>
            <dd className="font-mono break-all">{formatValue(value)}</dd>
          </div>
        );
      })}
    </dl>
  );
}

/** Loads the project's survey question labels when `names` hold a survey answer they may name. */
function useQuestionLabels(names: string[]) {
  const { projectId } = useParams({ strict: false });
  useSyncExternalStore(subscribeToLabels, labelsVersion);
  const wanted = projectId !== undefined && wantsQuestionLabels(projectId, names);
  useEffect(() => {
    if (!wanted || projectId === undefined) return;
    void api.surveyQuestionLabels(projectId).then(
      (answer) => rememberQuestionLabels(projectId, answer.labels),
      () => undefined,
    );
  }, [wanted, projectId]);
}
