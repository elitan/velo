import { useState } from "react";
import { DatabaseIcon, KeyRoundIcon, PlusIcon, Trash2Icon } from "lucide-react";
import {
  api,
  type BranchView,
  type CreateRoleOutput,
  type DatabaseInfo,
  type RoleInfo,
} from "northstack";
import { toast } from "sonner";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from "@/components/ui/table";
import { formatBytes } from "@/lib/format";
import { ConfirmDialog } from "./confirm-dialog";
import { GuardedButton } from "./guarded-button";
import { PanelBoundary, SkeletonRows } from "./panel-boundary";
import { NewDatabaseDialog, NewRoleDialog, RoleSecretDialog, type RoleSecret } from "./role-dialogs";
import { Section } from "./section";
import { isAwake, useLiveQuery } from "./use-live-query";
import { LiveGate } from "./wake-gate";

/** Postgres' own superuser and database. Kvist connects through both. */
const BUILT_IN = "postgres";

type Request =
  | { kind: "new-role" }
  | { kind: "reset-password"; role: RoleInfo }
  | { kind: "delete-role"; role: RoleInfo }
  | { kind: "new-database" }
  | { kind: "delete-database"; database: DatabaseInfo };

type TabProps = { view: BranchView; onRequest: (request: Request) => void };

export function RolesTab({ view }: { view: BranchView }) {
  const branchId = view.branch.id;
  const [request, setRequest] = useState<Request | null>(null);
  const [secret, setSecret] = useState<RoleSecret | null>(null);
  const props = { view, onRequest: setRequest };

  function showSecret(created: CreateRoleOutput, isNew: boolean) {
    setRequest(null);
    setSecret({ ...created, isNew });
  }

  return (
    <>
      <LiveGate
        key={branchId}
        views={[view]}
        query={[api.observability.listRoles, { branchId }]}
        reason="Roles and databases are read from a running server."
        action="Wake and show roles"
      >
        <RolesSection {...props} />
        <DatabasesSection {...props} />
      </LiveGate>
      {/* Outside the gate: a branch that falls asleep must not take a one-time password with it. */}
      {request ? (
        <PanelBoundary fallback={null}>
          <RequestDialog
            view={view}
            request={request}
            onClose={() => setRequest(null)}
            onSecret={showSecret}
          />
        </PanelBoundary>
      ) : null}
      {secret ? (
        <RoleSecretDialog
          secret={secret}
          connection={view.connection}
          onClose={() => setSecret(null)}
        />
      ) : null}
    </>
  );
}

function useRoles(view: BranchView) {
  return useLiveQuery(api.observability.listRoles, { branchId: view.branch.id }, [view]).data.roles;
}

function useDatabases(view: BranchView) {
  return useLiveQuery(api.observability.listDatabases, { branchId: view.branch.id }, [view]).data
    .databases;
}

const HEAD = "h-9 text-xs font-normal text-muted-foreground";

function RolesSection(props: TabProps) {
  return (
    <Section
      title="Roles"
      description="Who can sign in to this branch. A child branch starts with a copy of its parent's roles."
      actions={
        <Button
          variant="outline"
          size="sm"
          disabled={!isAwake(props.view)}
          onClick={() => props.onRequest({ kind: "new-role" })}
        >
          <PlusIcon />
          New role
        </Button>
      }
    >
      <PanelBoundary fallback={<SkeletonRows rows={2} />}>
        <RoleTable {...props} />
      </PanelBoundary>
    </Section>
  );
}

function RoleTable({ view, onRequest }: TabProps) {
  const roles = useRoles(view);
  const isAsleep = !isAwake(view);
  return (
    <Table>
      <TableHeader>
        <TableRow className="hover:bg-transparent">
          <TableHead className={`pl-4 ${HEAD}`}>Name</TableHead>
          <TableHead className={`w-full ${HEAD}`}>Can</TableHead>
          <TableHead>
            <span className="sr-only">Actions</span>
          </TableHead>
        </TableRow>
      </TableHeader>
      <TableBody>
        {roles.map((role) => (
          <TableRow key={role.name} className="h-12">
            <TableCell className="max-w-56 truncate pl-4 font-mono text-xs" title={role.name}>
              {role.name}
            </TableCell>
            <TableCell className="whitespace-normal">
              <RoleAttributes role={role} />
            </TableCell>
            <TableCell className="pr-3">
              <div className="flex justify-end gap-1">
                <Button
                  variant="ghost"
                  size="sm"
                  className="text-muted-foreground"
                  aria-label={`Reset password for ${role.name}`}
                  disabled={isAsleep}
                  onClick={() => onRequest({ kind: "reset-password", role })}
                >
                  <KeyRoundIcon />
                  <span className="hidden sm:inline">Reset password</span>
                </Button>
                <GuardedButton
                  variant="ghost"
                  size="icon-sm"
                  aria-label={`Delete role ${role.name}`}
                  className="text-muted-foreground hover:text-destructive"
                  disabled={isAsleep}
                  blockedReason={
                    role.name === BUILT_IN ? "Built in. Kvist itself signs in with it." : undefined
                  }
                  onClick={() => onRequest({ kind: "delete-role", role })}
                >
                  <Trash2Icon />
                </GuardedButton>
              </div>
            </TableCell>
          </TableRow>
        ))}
      </TableBody>
    </Table>
  );
}

function RoleAttributes({ role }: { role: RoleInfo }) {
  const attributes = [
    role.superuser && "Superuser",
    role.canLogin && "Login",
    role.canCreateDb && "Create DB",
    role.replication && "Replication",
  ].filter((label) => label !== false);
  return (
    <div className="flex flex-wrap items-center gap-1">
      {attributes.map((label) => (
        <Badge
          key={label}
          variant="outline"
          className={
            label === "Superuser"
              ? "border-warn/25 bg-warn/10 font-normal text-warn"
              : "font-normal text-muted-foreground"
          }
        >
          {label}
        </Badge>
      ))}
      {attributes.length === 0 ? (
        <span className="text-xs text-muted-foreground">Nothing on its own</span>
      ) : null}
      {role.connectionLimit >= 0 ? (
        <span className="ml-1 text-xs text-muted-foreground tabular-nums">
          max {role.connectionLimit} connections
        </span>
      ) : null}
    </div>
  );
}

function DatabasesSection(props: TabProps) {
  return (
    <Section
      title="Databases"
      description="Separate databases inside this branch. They sleep, wake and roll back together."
      actions={
        <Button
          variant="outline"
          size="sm"
          disabled={!isAwake(props.view)}
          onClick={() => props.onRequest({ kind: "new-database" })}
        >
          <PlusIcon />
          New database
        </Button>
      }
    >
      <PanelBoundary fallback={<SkeletonRows rows={2} />}>
        <DatabaseTable {...props} />
      </PanelBoundary>
    </Section>
  );
}

function DatabaseTable({ view, onRequest }: TabProps) {
  const databases = useDatabases(view);
  return (
    <Table>
      <TableHeader>
        <TableRow className="hover:bg-transparent [&>th]:pr-6">
          <TableHead className={`pl-4 ${HEAD}`}>Name</TableHead>
          <TableHead className={HEAD}>Owner</TableHead>
          <TableHead className={`text-right ${HEAD}`}>Size</TableHead>
          <TableHead className={`hidden sm:table-cell ${HEAD}`}>Encoding</TableHead>
          <TableHead className="w-full">
            <span className="sr-only">Actions</span>
          </TableHead>
        </TableRow>
      </TableHeader>
      <TableBody>
        {databases.map((database) => (
          <TableRow key={database.name} className="h-12 [&>td]:pr-6">
            <TableCell className="max-w-56 pl-4 font-mono text-xs">
              <span className="flex min-w-0 items-center gap-2" title={database.name}>
                <DatabaseIcon className="size-3.5 shrink-0 text-muted-foreground" />
                <span className="truncate">{database.name}</span>
              </span>
            </TableCell>
            <TableCell className="max-w-40 truncate font-mono text-xs text-muted-foreground">
              {database.owner}
            </TableCell>
            <TableCell className="text-right font-mono text-xs tabular-nums">
              {formatBytes(database.sizeBytes)}
            </TableCell>
            <TableCell className="hidden text-xs text-muted-foreground sm:table-cell">
              {database.encoding}
            </TableCell>
            <TableCell className="!pr-3 text-right">
              <GuardedButton
                variant="ghost"
                size="icon-sm"
                aria-label={`Delete database ${database.name}`}
                className="text-muted-foreground hover:text-destructive"
                disabled={!isAwake(view)}
                blockedReason={
                  database.name === BUILT_IN ? "Built in. Kvist itself connects to it." : undefined
                }
                onClick={() => onRequest({ kind: "delete-database", database })}
              >
                <Trash2Icon />
              </GuardedButton>
            </TableCell>
          </TableRow>
        ))}
      </TableBody>
    </Table>
  );
}

function RequestDialog({
  view,
  request,
  onClose,
  onSecret,
}: {
  view: BranchView;
  request: Request;
  onClose: () => void;
  onSecret: (created: CreateRoleOutput, isNew: boolean) => void;
}) {
  const roles = useRoles(view);
  const databases = useDatabases(view);
  switch (request.kind) {
    case "new-role":
      return (
        <NewRoleDialog
          view={view}
          taken={roles.map((role) => role.name)}
          onClose={onClose}
          onCreated={(created) => onSecret(created, true)}
        />
      );
    case "new-database":
      return (
        <NewDatabaseDialog
          view={view}
          taken={databases.map((database) => database.name)}
          owners={roles.map((role) => role.name)}
          onClose={onClose}
        />
      );
    case "reset-password":
      return (
        <ResetPasswordDialog
          view={view}
          role={request.role}
          onClose={onClose}
          onReset={(created) => onSecret(created, false)}
        />
      );
    case "delete-role":
      return (
        <DeleteRoleDialog
          view={view}
          role={request.role}
          owned={databases.filter((database) => database.owner === request.role.name)}
          onClose={onClose}
        />
      );
    case "delete-database":
      return <DeleteDatabaseDialog view={view} database={request.database} onClose={onClose} />;
  }
}

function closeOn(onClose: () => void) {
  return function onOpenChange(open: boolean) {
    if (!open) onClose();
  };
}

function ResetPasswordDialog({
  view,
  role,
  onClose,
  onReset,
}: {
  view: BranchView;
  role: RoleInfo;
  onClose: () => void;
  onReset: (created: CreateRoleOutput) => void;
}) {
  const reset = api.observability.resetRolePassword.useMutation({ onSuccess: onReset });
  return (
    <ConfirmDialog
      open
      onOpenChange={closeOn(onClose)}
      title={`Reset the password for ${role.name}?`}
      description={
        <p>
          Kvist makes a new password and shows it once. The old one stops working for new
          connections. Open connections stay up.
        </p>
      }
      confirmLabel="Reset password"
      pendingLabel="Resetting…"
      pending={reset.isPending}
      error={reset.error?.message}
      onConfirm={() => reset.mutate({ branchId: view.branch.id, name: role.name })}
    />
  );
}

function DeleteRoleDialog({
  view,
  role,
  owned,
  onClose,
}: {
  view: BranchView;
  role: RoleInfo;
  owned: DatabaseInfo[];
  onClose: () => void;
}) {
  const remove = api.observability.deleteRole.useMutation({
    onSuccess: () => {
      onClose();
      toast.success(`Deleted role ${role.name}`);
    },
  });
  const isOwner = owned.length > 0;
  return (
    <ConfirmDialog
      open
      onOpenChange={closeOn(onClose)}
      title={isOwner ? `${role.name} still owns databases` : `Delete role ${role.name}?`}
      description={
        isOwner ? (
          <p>
            Delete {owned.map((database) => database.name).join(", ")} first, or give{" "}
            {owned.length === 1 ? "it" : "them"} another owner.
          </p>
        ) : (
          <p>
            Nobody can sign in to {view.branch.slug} as {role.name} anymore. Postgres refuses if the
            role still owns tables or has been granted access to something.
          </p>
        )
      }
      confirmLabel="Delete role"
      pendingLabel="Deleting…"
      destructive
      blocked={isOwner}
      pending={remove.isPending}
      error={remove.error?.message}
      onConfirm={() => remove.mutate({ branchId: view.branch.id, name: role.name })}
    />
  );
}

function DeleteDatabaseDialog({
  view,
  database,
  onClose,
}: {
  view: BranchView;
  database: DatabaseInfo;
  onClose: () => void;
}) {
  const remove = api.observability.deleteDatabase.useMutation({
    onSuccess: () => {
      onClose();
      toast.success(`Deleted database ${database.name}`);
    },
  });
  return (
    <ConfirmDialog
      open
      onOpenChange={closeOn(onClose)}
      title={`Delete database ${database.name}?`}
      description={
        <>
          <p>
            This removes every table in it, {formatBytes(database.sizeBytes)} in total, and
            disconnects anyone using it. Other branches keep their copy.
          </p>
          <p>Capture a snapshot of {view.branch.slug} first if you may want it back.</p>
        </>
      }
      confirmLabel="Delete database"
      pendingLabel="Deleting…"
      destructive
      pending={remove.isPending}
      error={remove.error?.message}
      onConfirm={() => remove.mutate({ branchId: view.branch.id, name: database.name })}
    />
  );
}
