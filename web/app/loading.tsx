import { Skeleton } from "@/components/ui/skeleton";
import { Page } from "@/components/kvist/section";

export default function LoadingPage() {
  return (
    <Page>
      <div role="status" className="appear-late flex flex-col gap-6">
        <span className="sr-only">Loading</span>
        <div className="flex flex-col gap-2">
          <Skeleton className="h-7 w-48" />
          <Skeleton className="h-5 w-64 max-w-full" />
        </div>
        <Skeleton className="h-80 w-full rounded-lg" />
      </div>
    </Page>
  );
}
