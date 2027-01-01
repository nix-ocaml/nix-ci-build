/** The workflow owns the child environment and the report location. */
export function runWrapped(options: {
  command: string;
  args: string[];
  commandEnv: NodeJS.ProcessEnv;
  endpoint: string;
  reportUrl?: string;
  invocationId?: string;
  finalFlushMs?: number;
  name?: string;
  matrix?: Record<string, unknown>;
  system?: string;
  warning?: (message: string) => void;
}): Promise<{ exitCode: number; status: string; invocationId: string; pending: number; telemetryError: boolean }>;
