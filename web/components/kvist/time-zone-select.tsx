import { useMemo, useState } from "react";
import { CheckIcon, ChevronsUpDownIcon, GlobeIcon } from "lucide-react";
import { Button } from "@/components/ui/button";
import { Popover, PopoverContent, PopoverTrigger } from "@/components/ui/popover";
import { COMMON_ZONES, detectTimeZone, listTimeZones, offsetLabel, zoneName } from "@/lib/timezone";
import { cn } from "@/lib/utils";
import { matches, SearchList, type SearchGroup, type SearchItem } from "./search-list";
import { LOCAL, setTimeZone, useTimeZone } from "./use-time-zone";

/** Picks the zone for every time on the page. `at` decides the offset, since clocks change. */
export function TimeZoneSelect({ id, at }: { id: string; at: number }) {
  const [open, setOpen] = useState(false);
  const { choice, zone } = useTimeZone();
  return (
    <Popover open={open} onOpenChange={setOpen}>
      <PopoverTrigger asChild>
        <Button
          id={id}
          variant="outline"
          size="sm"
          aria-haspopup="listbox"
          className="w-full min-w-0 justify-start px-2.5 text-xs font-normal sm:w-68"
        >
          <GlobeIcon className="size-3.5 text-muted-foreground" />
          <span className="truncate">
            {choice === LOCAL ? `Local (${zoneName(zone)})` : zoneName(zone)}
          </span>
          <span className="ml-auto text-muted-foreground tabular-nums">
            {zone === "UTC" ? null : offsetLabel(at, zone)}
          </span>
          <ChevronsUpDownIcon className="size-3.5 text-muted-foreground" />
        </Button>
      </PopoverTrigger>
      <PopoverContent align="end" className="w-80 max-w-[calc(100vw-2rem)] p-0">
        <ZoneList at={at} choice={choice} onDone={() => setOpen(false)} />
      </PopoverContent>
    </Popover>
  );
}

function ZoneList({
  at,
  choice,
  onDone,
}: {
  at: number;
  choice: string;
  onDone: () => void;
}) {
  const zones = useMemo(
    function describeZones() {
      const describe = (zone: string) => ({ zone, offset: offsetLabel(at, zone) });
      const all = listTimeZones();
      return {
        local: describe(detectTimeZone()),
        common: COMMON_ZONES.map(describe),
        rest: all.filter((zone) => !COMMON_ZONES.includes(zone)).map(describe),
      };
    },
    // Offsets are for the moment the list opened. They don't need to follow the clock.
    [],
  );

  function item(value: string, label: string, offset: string): SearchItem {
    return {
      id: value,
      onSelect: () => {
        setTimeZone(value);
        onDone();
      },
      content: (
        <>
          <CheckIcon className={cn(value !== choice && "invisible")} />
          <span className="truncate">{label}</span>
          <span className="ml-auto text-xs text-muted-foreground tabular-nums">{offset}</span>
        </>
      ),
    };
  }

  function groupsFor(query: string): SearchGroup[] {
    const { local, common, rest } = zones;
    const localLabel = `Local (${zoneName(local.zone)})`;
    const list = (from: typeof common) =>
      from
        .filter(({ zone, offset }) => matches(query, zoneName(zone), zone, offset))
        .map(({ zone, offset }) => item(zone, zoneName(zone), offset));
    return [
      {
        heading: "Suggested",
        items: [
          ...(matches(query, localLabel, local.offset)
            ? [item(LOCAL, localLabel, local.offset)]
            : []),
          ...(matches(query, "UTC GMT Zulu") ? [item("UTC", "UTC", "")] : []),
        ],
      },
      { heading: "Common", items: list(common) },
      { heading: "All time zones", items: list(rest) },
    ];
  }

  return (
    <SearchList
      label="Time zone"
      placeholder="Search city, region or UTC+2"
      groupsFor={groupsFor}
      startAt={choice}
      empty={(query) => `No time zone matches "${query}".`}
      className="h-80 max-h-[60dvh]"
    />
  );
}
