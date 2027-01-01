import { statusOf } from "./model.js";
import { Badge, Button, Select, TextField, Theme } from "@radix-ui/themes";
import { Search } from "lucide-react";

// Keep the palette and type scale shared by both the sign-in and run views.
export function DashboardTheme({ appearance, children }) {
  return (
    <Theme
      appearance={appearance}
      accentColor="violet"
      grayColor="slate"
      radius="medium"
      scaling="95%"
    >
      {children}
    </Theme>
  );
}

export function SearchField({ label, ...field }) {
  return (
    <TextField.Root aria-label={label} size="2" {...field}>
      <TextField.Slot>
        <Search size={14} aria-hidden="true" />
      </TextField.Slot>
    </TextField.Root>
  );
}

export function Choice({ label, options, value, onChange }) {
  return (
    <Select.Root size="2" value={value} onValueChange={onChange}>
      <Select.Trigger aria-label={label} className="choice-trigger" />
      <Select.Content position="popper" align="start">
        {options.map(({ value, label }) => (
          <Select.Item key={value} value={value}>
            {label}
          </Select.Item>
        ))}
      </Select.Content>
    </Select.Root>
  );
}

export function ToolButton({ label, active, href, ...props }) {
  return (
    <Button
      style={{ margin: 0 }}
      size="1"
      color={active ? "violet" : "gray"}
      variant={active ? "soft" : "ghost"}
      aria-pressed={active}
      asChild={Boolean(href)}
      {...props}
    >
      {href ? (
        <a href={href} target="_blank" rel="noreferrer">
          {label}
        </a>
      ) : (
        label
      )}
    </Button>
  );
}

export const STATUS_LABEL = {
  planned: "Planned",
  queued: "Queued",
  running: "Running",
  success: "Succeeded",
  failed: "Failed",
  cancelled: "Cancelled",
  blocked: "Blocked",
  unknown: "Unknown",
  incomplete: "Incomplete",
  stale: "No heartbeat",
  skipped: "Skipped",
};
export const STATUS_COLOR = {
  running: "#7b50c9",
  success: "#36a477",
  failed: "#dc535f",
  stale: "#c68d29",
  incomplete: "#c68d29",
  blocked: "#a77432",
  queued: "#6c86ba",
  planned: "#9da5b6",
  unknown: "#9da5b6",
  cancelled: "#8f96a3",
};

const badgeColors = {
  failed: "red",
  success: "green",
  running: "violet",
  incomplete: "amber",
  blocked: "amber",
  stale: "amber",
};
export function Status({ state, compact = false }) {
  const status = typeof state === "string" ? state : statusOf(state);
  const label = STATUS_LABEL[status] || status;
  if (compact)
    return (
      <span
        className={`status-dot ${status}`}
        style={{
          "--status-color": STATUS_COLOR[status] || STATUS_COLOR.unknown,
        }}
        title={label}
        aria-label={label}
      />
    );
  return (
    <Badge size="2" variant="soft" color={badgeColors[status] || "gray"}>
      {label}
    </Badge>
  );
}
