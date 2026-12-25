import { api, type BranchView } from "northstack";
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from "@/components/ui/select";
import { PanelBoundary } from "./panel-boundary";
import { isAwake, useLiveQuery } from "./use-live-query";

type Props = { view: BranchView; value: string; onChange: (database: string) => void };

/** Database names come from the running server, so a sleeping branch shows only the current one. */
export function DatabasePicker(props: Props) {
  const label = <span className="px-2 font-mono text-xs text-muted-foreground">{props.value}</span>;
  if (!isAwake(props.view)) return label;
  return (
    <PanelBoundary fallback={label} className="p-0">
      <DatabaseSelect {...props} />
    </PanelBoundary>
  );
}

function DatabaseSelect({ view, value, onChange }: Props) {
  const { databases } = useLiveQuery(
    api.observability.listDatabases,
    { branchId: view.branch.id },
    [view],
  ).data;
  return (
    <Select value={value} onValueChange={onChange}>
      <SelectTrigger size="sm" aria-label="Database" className="font-mono text-xs">
        <SelectValue placeholder={value} />
      </SelectTrigger>
      <SelectContent position="popper" align="end">
        {databases.map(({ name }) => (
          <SelectItem key={name} value={name} className="font-mono text-xs">
            {name}
          </SelectItem>
        ))}
      </SelectContent>
    </Select>
  );
}
