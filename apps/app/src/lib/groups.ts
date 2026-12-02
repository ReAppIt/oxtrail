import type { GroupType } from "@/lib/api";

/** The plural PostHog shows for a group type: its own, else "company(s)" for "company". */
export function plural(type: GroupType) {
  return type.name_plural || `${type.group_type}(s)`;
}
