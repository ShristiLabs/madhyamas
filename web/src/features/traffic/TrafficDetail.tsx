import { useState, useMemo, useCallback, useEffect } from "react";
import { Tabs, TabsContent, TabsList, TabsTrigger } from "@/components/ui/tabs";
import { Button } from "@/components/ui/button";
import {
  Copy,
  Download,
  Code2,
  FileText,
  Braces,
  Search,
  ChevronDown,
  FileArchive,
  Eye,
  EyeOff,
  Terminal,
  X,
  CheckCircle,
  XCircle,
  Zap,
} from "lucide-react";
import { JSONPath } from "jsonpath-plus";
import jmespath from "jmespath";
import { JsonView } from "@/features/traffic/JsonView";
import {
  decodeProtobufWire,
  formatHexDump,
  isLikelyBinary,
  isProtobufContentType,
} from "@/lib/protobuf";
import { Input } from "@/components/ui/input";
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuTrigger,
} from "@/components/ui/dropdown-menu";
import type { TrafficEntry } from "@/types/traffic";
import { apiGet } from "@/lib/api/client";
import { useToast } from "@/components/ui/use-toast";
import { useTrafficScriptTraces } from "@/lib/api/tools";
import type { ScriptTrace } from "@/lib/api/tools";

interface TrafficDetailProps {
  entry: TrafficEntry;
}

export function TrafficDetail({ entry }: TrafficDetailProps) {
  const { toast } = useToast();
  const [activeTab, setActiveTab] = useState("request");
  const [showRawRequest, setShowRawRequest] = useState(false);
  const [showRawResponse, setShowRawResponse] = useState(false);

  const rawRequest = useMemo(() => formatRawRequest(entry), [entry]);
  const rawResponse = useMemo(() => formatRawResponse(entry), [entry]);

  const handleCopyRaw = useCallback(
    async (text: string, label: string) => {
      await navigator.clipboard.writeText(text);
      toast({ description: `Raw ${label} copied to clipboard` });
    },
    [toast],
  );

  const handleCopyCurl = useCallback(async () => {
    const curl = generateCurl(entry);
    await navigator.clipboard.writeText(curl);
    toast({ description: "cURL command copied to clipboard" });
  }, [entry, toast]);

  const handleCopyHttpie = useCallback(async () => {
    const httpie = generateHttpie(entry);
    await navigator.clipboard.writeText(httpie);
    toast({ description: "HTTPie command copied to clipboard" });
  }, [entry, toast]);

  const handleCopyFetch = useCallback(async () => {
    const fetch = generateFetch(entry);
    await navigator.clipboard.writeText(fetch);
    toast({ description: "Fetch code copied to clipboard" });
  }, [entry, toast]);

  const handleCopyWget = useCallback(async () => {
    const wget = generateWget(entry);
    await navigator.clipboard.writeText(wget);
    toast({ description: "wget command copied to clipboard" });
  }, [entry, toast]);

  const handleExport = useCallback(() => {
    const data = JSON.stringify(entry, null, 2);
    const blob = new Blob([data], { type: "application/json" });
    const url = URL.createObjectURL(blob);
    const a = document.createElement("a");
    a.href = url;
    a.download = `request-${entry.id}.json`;
    a.click();
    URL.revokeObjectURL(url);
  }, [entry]);

  const handleExportHAR = useCallback(() => {
    const har = generateHAR(entry);
    const blob = new Blob([har], { type: "application/json" });
    const url = URL.createObjectURL(blob);
    const a = document.createElement("a");
    a.href = url;
    a.download = `request-${entry.id}.har`;
    a.click();
    URL.revokeObjectURL(url);
    toast({ description: "HAR file exported" });
  }, [entry, toast]);

  return (
    <div className="flex flex-col flex-1 min-h-0 overflow-y-auto">
      <div className="px-4 py-3 border-b bg-muted/50">
        <div className="flex items-center justify-between mb-2">
          <div className="flex items-center gap-2">
            <span
              className={`font-mono font-bold method-${entry.request.method.toLowerCase()}`}
            >
              {entry.request.method}
            </span>
            <span className="text-sm text-muted-foreground">
              {entry.response?.status_code || "Pending"}
            </span>
            {entry.response && (
              <span className="text-xs text-muted-foreground">
                {entry.response.duration_ms}ms
              </span>
            )}
          </div>
          <div className="flex gap-2">
            {/* Export Options */}
            <DropdownMenu>
              <DropdownMenuTrigger asChild>
                <Button variant="ghost" size="sm">
                  <Copy className="h-4 w-4 mr-1" />
                  Copy as
                  <ChevronDown className="h-3 w-3 ml-1" />
                </Button>
              </DropdownMenuTrigger>
              <DropdownMenuContent align="end">
                <DropdownMenuItem onClick={handleCopyCurl}>
                  <Code2 className="h-4 w-4 mr-2" />
                  cURL
                </DropdownMenuItem>
                <DropdownMenuItem onClick={handleCopyHttpie}>
                  <Code2 className="h-4 w-4 mr-2" />
                  HTTPie
                </DropdownMenuItem>
                <DropdownMenuItem onClick={handleCopyFetch}>
                  <Braces className="h-4 w-4 mr-2" />
                  JavaScript Fetch
                </DropdownMenuItem>
                <DropdownMenuItem onClick={handleCopyWget}>
                  <Download className="h-4 w-4 mr-2" />
                  wget
                </DropdownMenuItem>
              </DropdownMenuContent>
            </DropdownMenu>

            {/* Export */}
            <DropdownMenu>
              <DropdownMenuTrigger asChild>
                <Button variant="ghost" size="sm">
                  <Download className="h-4 w-4 mr-1" />
                  Export
                  <ChevronDown className="h-3 w-3 ml-1" />
                </Button>
              </DropdownMenuTrigger>
              <DropdownMenuContent align="end">
                <DropdownMenuItem onClick={handleExport}>
                  <FileText className="h-4 w-4 mr-2" />
                  JSON
                </DropdownMenuItem>
                <DropdownMenuItem onClick={handleExportHAR}>
                  <FileText className="h-4 w-4 mr-2" />
                  HAR
                </DropdownMenuItem>
              </DropdownMenuContent>
            </DropdownMenu>
          </div>
        </div>
        <div className="font-mono text-sm truncate">{entry.request.url}</div>
      </div>

      <Tabs
        value={activeTab}
        onValueChange={setActiveTab}
        className="flex-1 flex flex-col"
      >
        <div className="border-b px-4">
          <TabsList className="h-10">
            <TabsTrigger value="request">Request</TabsTrigger>
            <TabsTrigger value="response">Response</TabsTrigger>
            <TabsTrigger value="timing">Timing</TabsTrigger>
            {entry.script_intercepted && (
              <TabsTrigger value="scripts" className="gap-1">
                <Zap className="h-3 w-3 text-purple-500" />
                Scripts
              </TabsTrigger>
            )}
          </TabsList>
        </div>

        <TabsContent value="request" className="m-0" role="tabpanel">
          <div className="p-4 space-y-4">
            <div className="flex items-center justify-end">
              <button
                type="button"
                onClick={() => setShowRawRequest((v) => !v)}
                className="inline-flex items-center gap-1.5 text-xs font-medium text-primary hover:underline"
              >
                <FileText className="h-3.5 w-3.5" />
                {showRawRequest ? "Show formatted" : "View raw"}
              </button>
            </div>

            {showRawRequest ? (
              <RawMessageView
                content={rawRequest}
                isBase64Body={!!entry.request.body?.startsWith("base64:")}
                onCopy={() => handleCopyRaw(rawRequest, "request")}
              />
            ) : (
              <>
                {/* URL Section */}
                <div>
                  <h4 className="font-semibold mb-2 text-sm">URL</h4>
                  <div className="font-mono text-sm bg-muted p-2 rounded-md break-all">
                    {entry.request.url}
                  </div>
                </div>

                {/* HTTP Version */}
                {entry.request.http_version && (
                  <div>
                    <h4 className="font-semibold mb-2 text-sm">HTTP Version</h4>
                    <div className="font-mono text-sm bg-muted p-2 rounded-md">
                      {entry.request.http_version}
                    </div>
                  </div>
                )}

                {/* Request Headers Table */}
                <div>
                  <h4 className="font-semibold mb-2 text-sm">Headers</h4>
                  <HeadersTable headers={entry.request.headers} rawHeaders={entry.request.raw_headers} />
                </div>

                {/* Request Body */}
                <div>
                  <h4 className="font-semibold mb-2 text-sm">Body</h4>
                  <BodyView
                    key={`req-${entry.id}`}
                    body={entry.request.body}
                    contentType={entry.request.content_type}
                    headers={entry.request.headers}
                    entryId={entry.id}
                  />
                </div>
              </>
            )}
          </div>
        </TabsContent>

        <TabsContent value="response" className="m-0" role="tabpanel">
          <div className="p-4 space-y-4">
            {entry.response ? (
              <>
                <div className="flex items-center justify-end">
                  <button
                    type="button"
                    onClick={() => setShowRawResponse((v) => !v)}
                    className="inline-flex items-center gap-1.5 text-xs font-medium text-primary hover:underline"
                  >
                    <FileText className="h-3.5 w-3.5" />
                    {showRawResponse ? "Show formatted" : "View raw"}
                  </button>
                </div>

                {showRawResponse ? (
                  <RawMessageView
                    content={rawResponse}
                    isBase64Body={!!entry.response.body?.startsWith("base64:")}
                    onCopy={() => handleCopyRaw(rawResponse, "response")}
                  />
                ) : (
                  <>
                    {/* HTTP Status */}
                    <div>
                      <h4 className="font-semibold mb-2 text-sm">Status</h4>
                      <div className="flex items-center gap-2">
                        <span
                          className={`font-mono font-bold px-2 py-1 rounded text-sm ${
                            entry.response.status_code >= 200 &&
                            entry.response.status_code < 300
                              ? "bg-green-100 text-green-800 dark:bg-green-900 dark:text-green-200"
                              : entry.response.status_code >= 300 &&
                                  entry.response.status_code < 400
                                ? "bg-blue-100 text-blue-800 dark:bg-blue-900 dark:text-blue-200"
                                : entry.response.status_code >= 400 &&
                                    entry.response.status_code < 500
                                  ? "bg-yellow-100 text-yellow-800 dark:bg-yellow-900 dark:text-yellow-200"
                                  : "bg-red-100 text-red-800 dark:bg-red-900 dark:text-red-200"
                          }`}
                        >
                          {entry.response.status_code}{" "}
                          {entry.response.status_message || ""}
                        </span>
                      </div>
                    </div>

                    {/* HTTP Version (response) */}
                    {entry.response.http_version && (
                      <div>
                        <h4 className="font-semibold mb-2 text-sm">HTTP Version</h4>
                        <div className="font-mono text-sm bg-muted p-2 rounded-md">
                          {entry.response.http_version}
                        </div>
                      </div>
                    )}

                    {/* Response Headers Table */}
                    <div>
                      <h4 className="font-semibold mb-2 text-sm">Headers</h4>
                      <HeadersTable headers={entry.response.headers} rawHeaders={entry.response.raw_headers} />
                    </div>

                    {/* Response Body */}
                    <div>
                      <h4 className="font-semibold mb-2 text-sm">Body</h4>
                      <BodyView
                        key={`resp-${entry.id}`}
                        body={entry.response.body}
                        contentType={entry.response.content_type}
                        headers={entry.response.headers}
                        entryId={entry.id}
                      />
                    </div>
                  </>
                )}
              </>
            ) : (
              <div className="text-muted-foreground">No response yet</div>
            )}
          </div>
        </TabsContent>

        <TabsContent value="timing" className="m-0" role="tabpanel">
          <TimingPanel entry={entry} />
        </TabsContent>

        {entry.script_intercepted && (
          <TabsContent value="scripts" className="m-0" role="tabpanel">
            <ScriptTracesPanel trafficId={entry.id} />
          </TabsContent>
        )}
      </Tabs>
    </div>
  );
}

// ---------------------------------------------------------------------------
// Script traces panel — shows which scripts ran on this traffic entry
// ---------------------------------------------------------------------------

function ScriptTracesPanel({ trafficId }: { trafficId: string }) {
  const { data: traces = [], isLoading } = useTrafficScriptTraces(trafficId);

  if (isLoading) {
    return (
      <div className="p-4 text-sm text-muted-foreground">Loading script traces…</div>
    );
  }

  if (traces.length === 0) {
    return (
      <div className="p-4 text-sm text-muted-foreground">
        No script executions recorded for this request yet.  Executions may
        appear here shortly after the request flows through the pipeline.
      </div>
    );
  }

  return (
    <div className="p-4 space-y-3">
      <div className="text-sm text-muted-foreground">
        {traces.length} script execution{traces.length !== 1 ? "s" : ""} on
        this request:
      </div>
      {traces.map((trace, i) => (
        <ScriptTraceItem key={i} trace={trace} index={i} />
      ))}
    </div>
  );
}

function ScriptTraceItem({ trace, index }: { trace: ScriptTrace; index: number }) {
  return (
    <div className="border rounded-lg p-3 text-sm bg-card space-y-2">
      <div className="flex items-center gap-2">
        <span className="text-muted-foreground font-mono text-xs">{index + 1}.</span>
        {trace.success ? (
          <CheckCircle className="h-4 w-4 text-green-500" />
        ) : (
          <XCircle className="h-4 w-4 text-destructive" />
        )}
        <span className="font-medium">
          {trace.script_name ?? trace.script_id.slice(0, 8)}
        </span>
        {trace.hook && (
          <span className="px-1.5 py-0.5 bg-primary/10 text-primary rounded text-[10px] font-mono">
            {trace.hook}
          </span>
        )}
        <span className="text-muted-foreground text-xs ml-auto">
          {trace.duration_ms}ms
        </span>
      </div>
      <div className="text-xs text-muted-foreground">
        {new Date(trace.timestamp).toLocaleString()}
      </div>
      {trace.error && (
        <pre className="text-destructive text-xs whitespace-pre-wrap font-mono bg-destructive/10 p-2 rounded">
          {trace.error}
        </pre>
      )}
      {trace.console.length > 0 && (
        <div className="space-y-1">
          <div className="flex items-center gap-1 text-muted-foreground text-xs">
            <Terminal className="h-3 w-3" />
            <span>Console</span>
          </div>
          {trace.console.map((line, j) => (
            <pre
              key={j}
              className="text-xs whitespace-pre-wrap font-mono bg-muted p-1.5 rounded"
            >
              {line}
            </pre>
          ))}
        </div>
      )}
    </div>
  );
}

interface BodyViewProps {
  body?: string;
  contentType?: string;
  headers?: Record<string, string>;
  entryId?: string;
}

function getHeaderEntries(
  headers: Record<string, string>,
  rawHeaders?: [string, string][],
): [string, string][] {
  return rawHeaders && rawHeaders.length > 0 ? rawHeaders : Object.entries(headers);
}

function formatRawRequest(entry: TrafficEntry): string {
  const req = entry.request;
  const version = req.http_version || "HTTP/1.1";
  const target = req.path || "/";
  const lines: string[] = [`${req.method} ${target} ${version}`];
  const entries = getHeaderEntries(req.headers, req.raw_headers);
  const hasHost = entries.some(([k]) => k.toLowerCase() === "host");
  if (!hasHost && req.host) {
    lines.push(`Host: ${req.host}`);
  }
  for (const [k, v] of entries) {
    lines.push(`${k}: ${v}`);
  }
  if (req.body !== undefined && req.body !== "") {
    lines.push("", req.body);
  }
  return lines.join("\n");
}

function formatRawResponse(entry: TrafficEntry): string {
  const resp = entry.response;
  if (!resp) return "";
  const version = resp.http_version || "HTTP/1.1";
  const statusText = resp.status_message ? ` ${resp.status_message}` : "";
  const lines: string[] = [`${version} ${resp.status_code}${statusText}`];
  for (const [k, v] of getHeaderEntries(resp.headers, resp.raw_headers)) {
    lines.push(`${k}: ${v}`);
  }
  if (resp.body !== undefined && resp.body !== "") {
    lines.push("", resp.body);
  }
  return lines.join("\n");
}

function RawMessageView({
  content,
  isBase64Body,
  onCopy,
}: {
  content: string;
  isBase64Body: boolean;
  onCopy: () => void;
}) {
  return (
    <div className="space-y-2">
      <div className="flex items-center justify-between gap-2">
        <span className="text-xs text-muted-foreground">
          {isBase64Body
            ? "Raw HTTP message (binary/compressed body shown as captured with base64: prefix)"
            : "Raw HTTP message"}
        </span>
        <Button variant="ghost" size="sm" onClick={onCopy} className="h-7 px-2 text-xs">
          <Copy className="h-3.5 w-3.5 mr-1" />
          Copy raw
        </Button>
      </div>
      <pre className="font-mono text-xs bg-muted border border-border rounded-md p-3 overflow-x-auto whitespace-pre-wrap break-all leading-relaxed select-text">
        {content}
      </pre>
    </div>
  );
}

function HeadersTable({
  headers,
  rawHeaders,
}: {
  headers: Record<string, string>;
  rawHeaders?: [string, string][];
}) {
  const entries = getHeaderEntries(headers, rawHeaders);

  if (entries.length === 0) {
    return <div className="text-muted-foreground text-sm">No headers</div>;
  }

  return (
    <div className="border rounded-md overflow-hidden">
      <table className="w-full text-sm">
        <thead>
          <tr className="bg-muted/50 border-b">
            <th className="text-left p-2 font-semibold">Name</th>
            <th className="text-left p-2 font-semibold">Value</th>
          </tr>
        </thead>
        <tbody>
          {entries.map(([key, value], index) => (
            <tr
              key={key}
              className={index % 2 === 0 ? "bg-background" : "bg-muted/20"}
            >
              <td className="p-2 font-mono text-primary font-medium align-top">
                {key}
              </td>
              <td className="p-2 font-mono text-muted-foreground break-all">
                {value}
              </td>
            </tr>
          ))}
        </tbody>
      </table>
    </div>
  );
}

function formatBytes(bytes: number): string {
  if (bytes === 0) return "0 B";
  const k = 1024;
  const sizes = ["B", "KB", "MB", "GB"];
  const i = Math.floor(Math.log(bytes) / Math.log(k));
  return Math.round((bytes / Math.pow(k, i)) * 100) / 100 + " " + sizes[i];
}

function miniBarColor(statusCode?: number): string {
  if (!statusCode) return "bg-muted-foreground/40";
  const cls = Math.floor(statusCode / 100);
  switch (cls) {
    case 2:
      return "bg-success/70";
    case 3:
      return "bg-primary/70";
    case 4:
      return "bg-warning/70";
    case 5:
      return "bg-destructive/70";
    default:
      return "bg-muted-foreground/40";
  }
}

function formatDuration(ms: number): string {
  if (ms >= 60_000) {
    const mins = Math.floor(ms / 60_000);
    const secs = ((ms % 60_000) / 1000).toFixed(1);
    return `${mins}m ${secs}s`;
  }
  if (ms >= 1000) {
    return `${(ms / 1000).toFixed(2)}s`;
  }
  return `${ms}ms`;
}

function formatThroughput(bytes: number, ms: number): string | null {
  if (bytes <= 0 || ms <= 0) return null;
  const bytesPerSec = (bytes * 1000) / ms;
  return `${formatBytes(bytesPerSec)}/s`;
}

interface TimingPhase {
  key: string;
  label: string;
  description: string;
  ms: number;
  startOffsetMs: number;
  colorClass: string;
  /** Optional status label shown instead of `0ms` (e.g. "Reused", "N/A"). */
  note?: string;
  showWhenZero?: boolean;
  /** Exclude from stacked overview bar / legend when purely informational. */
  informationalOnly?: boolean;
}

function TimingPanel({ entry }: { entry: TrafficEntry }) {
  const response = entry.response;
  const timing = response?.timing;
  const requestSize = entry.request_size ?? entry.request.body?.length ?? 0;
  const responseSize = entry.response_size ?? response?.body?.length ?? 0;
  const protocol =
    response?.http_version ?? entry.request.http_version ?? "HTTP/1.1";
  const isHttps = entry.request.url.toLowerCase().startsWith("https://");

  const hasConnectionMetrics =
    !!timing &&
    (timing.conn_reused ||
      timing.dns_ms !== undefined ||
      timing.tcp_ms !== undefined ||
      timing.tls_ms !== undefined);

  const phases: TimingPhase[] = useMemo(() => {
    if (!timing) return [];
    const list: TimingPhase[] = [];
    let cursor = 0;

    const pushPhase = (
      phase: Omit<TimingPhase, "startOffsetMs">,
    ) => {
      list.push({ ...phase, startOffsetMs: cursor });
      if (!phase.informationalOnly) {
        cursor += phase.ms;
      }
    };

    pushPhase({
      key: "queueing",
      label: "Queueing / Stalled",
      description:
        "Time spent waiting in the proxy pipeline before opening or acquiring an upstream connection (block list, rewrites, request scripts/plugins, mocks, breakpoints).",
      ms: timing.prep_ms,
      colorClass: "bg-slate-400/80",
      showWhenZero: true,
    });

    if (timing.throttle_ms > 0) {
      pushPhase({
        key: "throttle",
        label: "Throttle Delay",
        description:
          "Artificial latency added by the active throttle profile before dispatching upstream.",
        ms: timing.throttle_ms,
        colorClass: "bg-amber-500/85",
      });
    }

    const reused = !!timing.conn_reused;

    // DNS Lookup
    if (hasConnectionMetrics) {
      pushPhase({
        key: "dns",
        label: "DNS Lookup",
        description:
          "Time spent resolving the domain name into an IP address.",
        ms: reused ? 0 : (timing.dns_ms ?? 0),
        colorClass: "bg-teal-500/85",
        note: reused ? "Reused" : undefined,
        showWhenZero: true,
      });

      // Initial Connection (TCP Handshake)
      pushPhase({
        key: "tcp",
        label: "Initial Connection (TCP)",
        description:
          "Time required to establish a TCP connection with the upstream server.",
        ms: reused ? 0 : (timing.tcp_ms ?? 0),
        colorClass: "bg-orange-500/85",
        note: reused ? "Reused" : undefined,
        showWhenZero: true,
      });

      // SSL / TLS Handshake (HTTPS only or when recorded)
      if (isHttps || timing.tls_ms !== undefined) {
        pushPhase({
          key: "tls",
          label: "SSL / TLS Handshake",
          description:
            "Time spent negotiating encryption keys and ALPN protocol for HTTPS.",
          ms: reused ? 0 : (timing.tls_ms ?? 0),
          colorClass: "bg-fuchsia-500/85",
          note: reused ? "Reused" : undefined,
          showWhenZero: true,
        });
      }
    } else {
      pushPhase({
        key: "connect-unavailable",
        label: "DNS / TCP / TLS",
        description:
          "Not separated for this request (sent via upstream proxy or captured before connection instrumentation). Included in Waiting (TTFB) below.",
        ms: 0,
        colorClass: "bg-teal-500/40",
        note: "—",
        informationalOnly: true,
      });
    }

    // Request Sent
    pushPhase({
      key: "request_sent",
      label: "Request Sent",
      description:
        "Time taken to transmit the HTTP request headers and body to the server.",
      ms: timing.request_sent_ms ?? 0,
      colorClass: "bg-indigo-400/90",
      showWhenZero: true,
    });

    // Waiting for Server Response (TTFB)
    pushPhase({
      key: "waiting",
      label: "Waiting for Server Response (TTFB)",
      description:
        "Time to First Byte — network round-trip latency plus the server's backend processing time before sending response headers back.",
      ms: timing.waiting_ms,
      colorClass: "bg-sky-500/85",
      showWhenZero: true,
    });

    // Content Download
    pushPhase({
      key: "download",
      label: "Content Download",
      description: timing.streaming
        ? "Streamed incrementally to the client (see Stream Open Duration below)."
        : "Time required to receive the complete response payload from the server.",
      ms: timing.download_ms,
      colorClass: "bg-emerald-500/85",
      showWhenZero: !timing.streaming,
    });

    // Response Processing (only show when non-zero so standard 7-phase view stays crisp)
    if (timing.processing_ms > 0) {
      pushPhase({
        key: "processing",
        label: "Response Processing",
        description:
          "Post-response proxy work (response rewrites, scripts/plugins, and response breakpoints).",
        ms: timing.processing_ms,
        colorClass: "bg-violet-500/85",
      });
    }

    return list;
  }, [timing, hasConnectionMetrics, isHttps]);

  const totalPipelineMs = phases.reduce(
    (sum, p) => (p.informationalOnly ? sum : sum + p.ms),
    0,
  );
  const scaleMax = Math.max(totalPipelineMs, 1);
  const downloadSpeed =
    timing && !timing.streaming
      ? formatThroughput(response?.body?.length ?? 0, timing.download_ms)
      : null;

  return (
    <div className="p-4 space-y-5">
      <div>
        <div className="mb-3 flex items-center justify-between gap-2">
          <div className="flex items-center gap-2">
            <h4 className="font-semibold text-sm">Request Timing</h4>
            {timing && hasConnectionMetrics && (
              <span
                className={`rounded px-1.5 py-0.5 text-[10px] font-medium ${
                  timing.conn_reused
                    ? "bg-muted text-muted-foreground"
                    : "bg-teal-500/15 text-teal-400"
                }`}
              >
                {timing.conn_reused ? "Connection reused" : "New connection"}
              </span>
            )}
          </div>
          {response && (
            <span className="font-mono text-xs text-muted-foreground">
              {timing?.streaming
                ? `TTFB ${formatDuration(response.duration_ms)}`
                : `Total ${formatDuration(timing ? totalPipelineMs : response.duration_ms)}`}
            </span>
          )}
        </div>

        <MiniWaterfall entry={entry} phases={phases} totalMs={totalPipelineMs} />

        {timing && (
          <div className="space-y-1">
            <div className="flex items-center justify-between mb-2">
              <h5 className="text-xs font-semibold uppercase tracking-wide text-muted-foreground">
                Waterfall Breakdown
              </h5>
              <span className="text-[11px] font-mono text-muted-foreground">
                0ms → {formatDuration(totalPipelineMs)}
              </span>
            </div>
            <div className="divide-y divide-border rounded-md border border-border bg-card">
              {phases.map((phase) => {
                const pct =
                  !phase.informationalOnly && totalPipelineMs > 0
                    ? (phase.ms / totalPipelineMs) * 100
                    : 0;
                const leftPct = (phase.startOffsetMs / scaleMax) * 100;
                const widthPct =
                  phase.ms > 0 ? (phase.ms / scaleMax) * 100 : 0;
                return (
                  <div key={phase.key} className="p-2.5 space-y-1.5">
                    <div className="flex items-center justify-between gap-3">
                      <div className="flex items-center gap-2 min-w-0">
                        <span
                          className={`inline-block h-2.5 w-2.5 shrink-0 rounded-sm ${phase.colorClass}`}
                        />
                        <span className="text-sm font-medium truncate">
                          {phase.label}
                        </span>
                      </div>
                      <div className="flex items-center gap-3 shrink-0 font-mono text-xs">
                        <span className="text-muted-foreground w-14 text-right">
                          {phase.note
                            ? phase.note
                            : totalPipelineMs > 0
                              ? `${pct.toFixed(1)}%`
                              : "—"}
                        </span>
                        <span className="font-semibold w-16 text-right">
                          {phase.informationalOnly
                            ? "—"
                            : formatDuration(phase.ms)}
                        </span>
                      </div>
                    </div>
                    <div className="relative h-2 w-full overflow-hidden rounded-sm bg-muted/40">
                      {widthPct > 0 && (
                        <div
                          className={`absolute top-0 bottom-0 rounded-sm ${phase.colorClass}`}
                          style={{
                            left: `${Math.min(leftPct, 99.5)}%`,
                            width: `${widthPct}%`,
                            minWidth: "2px",
                          }}
                          title={`${phase.label}: ${formatDuration(phase.ms)} (starts at ${formatDuration(phase.startOffsetMs)})`}
                        />
                      )}
                    </div>
                    <p className="text-xs text-muted-foreground leading-relaxed">
                      {phase.description}
                    </p>
                  </div>
                );
              })}
            </div>
          </div>
        )}

        {timing?.streaming && (
          <div className="mt-4 rounded-md border border-sky-500/30 bg-sky-500/10 p-3 space-y-1.5">
            <div className="flex items-center justify-between text-xs">
              <span className="font-semibold text-sky-400">
                Streaming Response (SSE / Push)
              </span>
              <span className="font-mono text-sky-300">
                {timing.stream_duration_ms !== undefined
                  ? formatDuration(timing.stream_duration_ms)
                  : "Open"}
              </span>
            </div>
            <div className="flex justify-between text-xs">
              <span className="text-muted-foreground">
                Time to First Byte (TTFB)
              </span>
              <span className="font-mono">
                {formatDuration(timing.waiting_ms)}
              </span>
            </div>
            <div className="flex justify-between text-xs">
              <span className="text-muted-foreground">
                Stream Open Duration
              </span>
              <span className="font-mono">
                {timing.stream_duration_ms !== undefined
                  ? formatDuration(timing.stream_duration_ms)
                  : "In progress"}
              </span>
            </div>
            <p className="text-[11px] text-muted-foreground leading-relaxed pt-0.5">
              Long-lived streams stay open waiting for server events, so the
              traffic list Time column reports TTFB rather than total open time.
            </p>
          </div>
        )}

        {response && !timing && (
          <p className="text-xs text-muted-foreground rounded-md border border-border bg-muted/20 p-2.5">
            Detailed phase breakdown is not available for this entry (captured
            before timing instrumentation or served locally without contacting
            upstream).
          </p>
        )}
      </div>

      <div>
        <h5 className="text-xs font-semibold uppercase tracking-wide text-muted-foreground mb-2">
          Summary
        </h5>
        <div className="divide-y divide-border rounded-md border border-border px-3">
          <div className="flex justify-between items-center py-2">
            <span className="text-sm text-muted-foreground">Timestamp</span>
            <span className="font-mono text-sm">
              {new Date(entry.timestamp).toLocaleString()}
            </span>
          </div>
          <div className="flex justify-between items-center py-2">
            <span className="text-sm text-muted-foreground">Protocol</span>
            <span className="font-mono text-sm">{protocol}</span>
          </div>
          {response && (
            <>
              <div className="flex justify-between items-center py-2">
                <span className="text-sm text-muted-foreground">Status</span>
                <span className="font-mono text-sm">
                  {response.status_code}
                  {response.status_message ? ` ${response.status_message}` : ""}
                </span>
              </div>
              <div className="flex justify-between items-center py-2">
                <span className="text-sm text-muted-foreground">
                  {timing?.streaming
                    ? "Response Latency (TTFB)"
                    : "Upstream Duration"}
                </span>
                <span className="font-mono text-sm font-semibold">
                  {formatDuration(response.duration_ms)}
                </span>
              </div>
              {timing && totalPipelineMs !== response.duration_ms && (
                <div className="flex justify-between items-center py-2">
                  <span className="text-sm text-muted-foreground">
                    Total Pipeline Time
                  </span>
                  <span className="font-mono text-sm">
                    {formatDuration(totalPipelineMs)}
                  </span>
                </div>
              )}
              <div className="flex justify-between items-center py-2">
                <span className="text-sm text-muted-foreground">
                  Request Size
                </span>
                <span className="font-mono text-sm">
                  {formatBytes(requestSize)}
                </span>
              </div>
              <div className="flex justify-between items-center py-2">
                <span className="text-sm text-muted-foreground">
                  Response Size
                </span>
                <span className="font-mono text-sm">
                  {formatBytes(responseSize)}
                </span>
              </div>
              {downloadSpeed && (
                <div className="flex justify-between items-center py-2">
                  <span className="text-sm text-muted-foreground">
                    Download Throughput
                  </span>
                  <span className="font-mono text-sm">{downloadSpeed}</span>
                </div>
              )}
            </>
          )}
        </div>
      </div>
    </div>
  );
}

function MiniWaterfall({
  entry,
  phases,
  totalMs,
}: {
  entry: TrafficEntry;
  phases: TimingPhase[];
  totalMs: number;
}) {
  const hasResponse = !!entry.response;
  const legacyDuration = entry.response?.duration_ms ?? 0;
  const visiblePhases = phases.filter((p) => !p.informationalOnly);
  const hasBreakdown = visiblePhases.length > 0;
  const displayTotal = hasBreakdown ? totalMs : legacyDuration;
  const scaleMax = Math.max(displayTotal, 100);

  return (
    <div className="mb-4 rounded-md border border-border bg-muted/20 p-3">
      <div className="mb-1.5 flex items-center justify-between text-2xs text-muted-foreground">
        <span>
          {hasBreakdown ? "Timeline Overview" : "Duration"}
        </span>
        <span className="font-mono">
          {hasResponse ? formatDuration(displayTotal) : "Pending"}
        </span>
      </div>
      <div className="relative flex h-5 w-full overflow-hidden rounded-sm bg-muted/40">
        {hasResponse && hasBreakdown ? (
          visiblePhases.map((phase) => {
            if (phase.ms <= 0) return null;
            const widthPct = (phase.ms / scaleMax) * 100;
            return (
              <div
                key={phase.key}
                className={`h-full ${phase.colorClass} transition-all`}
                style={{ width: `${widthPct}%`, minWidth: "2px" }}
                title={`${phase.label}: ${formatDuration(phase.ms)}`}
              />
            );
          })
        ) : hasResponse ? (
          <div
            className={`h-full rounded-sm ${miniBarColor(entry.response?.status_code)}`}
            style={{ width: `${Math.max((legacyDuration / scaleMax) * 100, 1)}%` }}
          />
        ) : null}
      </div>
      <div className="mt-1 flex justify-between text-2xs text-muted-foreground font-mono">
        <span>0ms</span>
        <span>{formatDuration(Math.round(scaleMax / 2))}</span>
        <span>{formatDuration(scaleMax)}</span>
      </div>
      {hasBreakdown && (
        <div className="mt-2.5 flex flex-wrap gap-x-3 gap-y-1 text-[11px] text-muted-foreground">
          {visiblePhases
            .filter((p) => p.ms > 0 || p.showWhenZero)
            .map((p) => (
              <span key={p.key} className="inline-flex items-center gap-1.5">
                <span
                  className={`inline-block h-2 w-2 rounded-sm ${p.colorClass}`}
                />
                <span>{p.label}</span>
              </span>
            ))}
        </div>
      )}
    </div>
  );
}

type JsonQueryMode = "none" | "jsonpath" | "jmespath";

function BodyView({ body, contentType, headers, entryId }: BodyViewProps) {
  const [searchTerm, setSearchTerm] = useState("");
  const [showDecompressed, setShowDecompressed] = useState(true);
  const [showAsImage, setShowAsImage] = useState(true);
  const [imageError, setImageError] = useState(false);
  const [queryMode, setQueryMode] = useState<JsonQueryMode>("none");
  const [queryString, setQueryString] = useState("");
  const [binaryViewMode, setBinaryViewMode] = useState<
    "decoded" | "hex" | "text"
  >("decoded");

  // Check for Content-Encoding header (case-insensitive)
  const contentEncoding = useMemo(() => {
    if (!headers) return undefined;
    const entry = Object.entries(headers).find(([k]) =>
      k.toLowerCase() === "content-encoding",
    );
    return entry?.[1];
  }, [headers]);

  const isCompressed = !!contentEncoding;

  // zstd is not supported by the browser's DecompressionStream API, so it
  // must be decompressed by the backend via the ?decompressed=true endpoint.
  const isZstd = useMemo(
    () => contentEncoding?.toLowerCase().trim() === "zstd",
    [contentEncoding],
  );

  // Detect image content types
  const isImage = useMemo(() => {
    if (!contentType) return false;
    const ct = contentType.toLowerCase();
    return ct.startsWith("image/");
  }, [contentType]);

  // Decode body: handles base64 prefix, and async decompression when
  // Content-Encoding is present and the user wants the decompressed view.
  // Tracks both the text representation (for text display) and the raw
  // bytes (for image data URLs and downloads).
  const [decodedBody, setDecodedBody] = useState("");
  const [rawBytes, setRawBytes] = useState<Uint8Array | null>(null);

  useEffect(() => {
    if (!body) {
      setDecodedBody("");
      setRawBytes(null);
      return;
    }

    const bodyStr = body;
    let cancelled = false;

    async function decode() {
      // Step 1: Get raw bytes from the body string (may be base64-encoded)
      let bytes: Uint8Array;
      if (bodyStr.startsWith("base64:")) {
        const b64Data = bodyStr.slice(7);
        try {
          const binaryStr = atob(b64Data);
          bytes = new Uint8Array(binaryStr.length);
          for (let i = 0; i < binaryStr.length; i++) {
            bytes[i] = binaryStr.charCodeAt(i);
          }
        } catch {
          if (!cancelled) {
            setDecodedBody(bodyStr);
            setRawBytes(null);
          }
          return;
        }
      } else {
        bytes = new TextEncoder().encode(bodyStr);
      }

      // Step 2: If compressed and decompression is requested, use
      // DecompressionStream to decompress the raw bytes. For zstd (not
      // supported by the browser), fetch the decompressed body from the
      // backend via the ?decompressed=true endpoint.
      if (isCompressed && showDecompressed && contentEncoding) {
        if (isZstd && entryId) {
          // zstd is not supported by DecompressionStream — fetch the
          // decompressed body from the backend.
          try {
            const decompressedEntry = await apiGet<TrafficEntry>(
              `/traffic/${entryId}?decompressed=true`,
            );
            if (cancelled) return;
            const decompressedBody = decompressedEntry.response?.body;
            if (decompressedBody) {
              let decBytes: Uint8Array;
              if (decompressedBody.startsWith("base64:")) {
                const b64Data = decompressedBody.slice(7);
                const binaryStr = atob(b64Data);
                decBytes = new Uint8Array(binaryStr.length);
                for (let i = 0; i < binaryStr.length; i++) {
                  decBytes[i] = binaryStr.charCodeAt(i);
                }
              } else {
                decBytes = new TextEncoder().encode(decompressedBody);
              }
              setRawBytes(decBytes);
              setDecodedBody(
                new TextDecoder("utf-8", { fatal: false }).decode(decBytes),
              );
            } else {
              if (!cancelled) {
                setRawBytes(bytes);
                setDecodedBody(
                  `[Decompression returned empty body, encoding: ${contentEncoding}]`,
                );
              }
            }
          } catch {
            if (!cancelled) {
              setRawBytes(bytes);
              setDecodedBody(
                `[Decompression failed — showing raw data, ${bytes.length} bytes, encoding: ${contentEncoding}]`,
              );
            }
          }
        } else {
          const encoding = contentEncoding.toLowerCase().trim();
          try {
            const format = encoding === "x-gzip" ? "gzip" : encoding;
            const ds = new DecompressionStream(format as CompressionFormat);
            const blob = new Blob([bytes.buffer as ArrayBuffer]);
            const stream = blob.stream().pipeThrough(ds);
            const buffer = await new Response(stream).arrayBuffer();
            if (cancelled) return;
            const decompressed = new Uint8Array(buffer);
            setRawBytes(decompressed);
            setDecodedBody(
              new TextDecoder("utf-8", { fatal: false }).decode(decompressed),
            );
          } catch {
            // Decompression failed — fall back to showing raw bytes
            if (!cancelled) {
              setRawBytes(bytes);
              setDecodedBody(
                `[Decompression failed — showing raw data, ${bytes.length} bytes, encoding: ${contentEncoding}]`,
              );
            }
          }
        }
      } else if (isCompressed && !showDecompressed) {
        // Show raw compressed data info
        if (!cancelled) {
          setRawBytes(bytes);
          setDecodedBody(
            `[Raw compressed data: ${bytes.length} bytes, encoding: ${contentEncoding}]`,
          );
        }
      } else {
        // Not compressed — decode bytes as UTF-8
        if (!cancelled) {
          setRawBytes(bytes);
          try {
            setDecodedBody(
              new TextDecoder("utf-8", { fatal: false }).decode(bytes),
            );
          } catch {
            setDecodedBody(bodyStr);
          }
        }
      }
    }

    decode();
    return () => {
      cancelled = true;
    };
  }, [body, isCompressed, showDecompressed, contentEncoding, isZstd, entryId]);

  // Build a data URL for image display from raw bytes + content type.
  const imageDataUrl = useMemo(() => {
    if (!isImage || !rawBytes || rawBytes.length === 0) return undefined;
    // For SVG, the body may be text (not base64-prefixed), so use the
    // raw text directly with a data URL.
    if (contentType?.includes("svg")) {
      const svgText = new TextDecoder("utf-8", { fatal: false }).decode(
        rawBytes,
      );
      return `data:image/svg+xml;utf8,${encodeURIComponent(svgText)}`;
    }
    // For binary image formats, use base64 data URL. Build in chunks to
    // avoid call stack limits with String.fromCharCode(...spread) on large
    // images.
    const chunkSize = 8192;
    let binaryStr = "";
    for (let i = 0; i < rawBytes.length; i += chunkSize) {
      const chunk = rawBytes.subarray(i, Math.min(i + chunkSize, rawBytes.length));
      binaryStr += String.fromCharCode.apply(null, Array.from(chunk));
    }
    const b64 = btoa(binaryStr);
    return `data:${contentType};base64,${b64}`;
  }, [isImage, rawBytes, contentType]);

  // Derive a file extension from content type for downloads.
  const fileExtension = useMemo(() => {
    if (!contentType) return "bin";
    const ct = contentType.toLowerCase().split(";")[0].trim();
    const map: Record<string, string> = {
      "image/png": "png",
      "image/jpeg": "jpg",
      "image/gif": "gif",
      "image/webp": "webp",
      "image/svg+xml": "svg",
      "image/x-icon": "ico",
      "image/bmp": "bmp",
      "image/avif": "avif",
      "image/tiff": "tiff",
      "application/x-protobuf": "pb",
      "application/protobuf": "pb",
      "application/vnd.google.protobuf": "pb",
      "application/grpc": "bin",
      "application/octet-stream": "bin",
    };
    return map[ct] || "bin";
  }, [contentType]);

  const isProtobuf = useMemo(
    () => isProtobufContentType(contentType),
    [contentType],
  );

  const isGrpcContent = useMemo(
    () => contentType?.toLowerCase().includes("application/grpc") ?? false,
    [contentType],
  );

  const isBinary = useMemo(() => {
    if (isImage || isProtobuf) return false;
    return rawBytes ? isLikelyBinary(rawBytes, contentType) : false;
  }, [isImage, isProtobuf, rawBytes, contentType]);

  const protoResult = useMemo(() => {
    if (!isProtobuf || !rawBytes) return null;
    return decodeProtobufWire(rawBytes, { grpcFramed: isGrpcContent });
  }, [isProtobuf, rawBytes, isGrpcContent]);

  const hexDump = useMemo(() => {
    if ((!isProtobuf && !isBinary) || !rawBytes) return "";
    return formatHexDump(rawBytes);
  }, [isProtobuf, isBinary, rawBytes]);

  // Effective view mode for protobuf/binary bodies.
  const activeBinaryMode = useMemo(() => {
    if (isProtobuf) {
      if (binaryViewMode === "decoded" && protoResult && !protoResult.ok) {
        return "hex";
      }
      return binaryViewMode;
    }
    if (isBinary) {
      return binaryViewMode === "text" ? "text" : "hex";
    }
    return "text";
  }, [isProtobuf, isBinary, binaryViewMode, protoResult]);

  const handleDownload = useCallback(() => {
    if (!rawBytes) return;
    const blob = new Blob([rawBytes.buffer as ArrayBuffer], {
      type: contentType || "application/octet-stream",
    });
    const url = URL.createObjectURL(blob);
    const a = document.createElement("a");
    a.href = url;
    a.download = `response.${fileExtension}`;
    document.body.appendChild(a);
    a.click();
    document.body.removeChild(a);
    URL.revokeObjectURL(url);
  }, [rawBytes, contentType, fileExtension]);

  // Calculate values before early return
  const isJson = decodedBody
    ? contentType?.includes("application/json") ||
      decodedBody.startsWith("{") ||
      decodedBody.startsWith("[")
    : false;

  const parsedJson = useMemo(() => {
    if (!decodedBody || !isJson) return null;
    try {
      return JSON.parse(decodedBody);
    } catch {
      return null;
    }
  }, [isJson, decodedBody]);

  // Apply JSONPath or JMESPath query to the parsed JSON.
  // Returns { result, error } where result is the queried data (or null
  // if no query is active / query failed), and error is an error message.
  const queryResult = useMemo(() => {
    if (!parsedJson || queryMode === "none" || !queryString.trim()) {
      return { result: null as unknown, error: undefined as string | undefined };
    }
    try {
      if (queryMode === "jsonpath") {
        const res = JSONPath({ path: queryString, json: parsedJson });
        // JSONPath always returns an array; unwrap single-element arrays
        // for a cleaner display.
        const unwrapped = Array.isArray(res) && res.length === 1 ? res[0] : res;
        return { result: unwrapped, error: undefined };
      }
      // jmespath
      const res = jmespath.search(parsedJson, queryString);
      return { result: res, error: undefined };
    } catch (e) {
      return { result: null, error: e instanceof Error ? e.message : String(e) };
    }
  }, [parsedJson, queryMode, queryString]);

  // The effective JSON data to display: query result if a query is active,
  // otherwise the full parsed JSON.
  const effectiveJson = useMemo(() => {
    if (queryMode !== "none" && queryString.trim() && parsedJson) {
      return queryResult.error ? null : queryResult.result;
    }
    return parsedJson;
  }, [queryMode, queryString, parsedJson, queryResult]);

  const displayBody = useMemo(() => {
    if (isProtobuf || isBinary) {
      if (activeBinaryMode === "hex") return hexDump;
      if (activeBinaryMode === "decoded" && protoResult?.ok) {
        return JSON.stringify(protoResult.data, null, 2);
      }
    }
    if (!decodedBody) return "";

    // If query produced an error, show it
    if (isJson && queryResult.error) {
      return `Query error: ${queryResult.error}`;
    }
    return decodedBody;
  }, [
    isProtobuf,
    isBinary,
    activeBinaryMode,
    hexDump,
    protoResult,
    decodedBody,
    isJson,
    queryResult,
  ]);

  const handleCopy = async () => {
    await navigator.clipboard.writeText(displayBody);
  };

  // Early return after all hooks
  if (!body) {
    return <div className="text-muted-foreground">No body</div>;
  }

  return (
    <div className="space-y-2">
      {/* Toolbar */}
      <div className="flex items-center gap-2 flex-wrap">
        {isCompressed && (
          <Button
            variant={showDecompressed ? "default" : "outline"}
            size="sm"
            onClick={() => setShowDecompressed(!showDecompressed)}
            title={
              showDecompressed
                ? "Show raw compressed data"
                : "Decompress body"
            }
          >
            <FileArchive className="h-4 w-4 mr-1" />
            {showDecompressed
              ? `Decompressed (${contentEncoding})`
              : `Raw (${contentEncoding})`}
          </Button>
        )}
        {isZstd && (
          <span className="text-xs font-mono px-2 py-0.5 rounded bg-purple-100 text-purple-800 dark:bg-purple-900 dark:text-purple-200">
            zstd
          </span>
        )}
        {isImage && imageDataUrl && (
          <Button
            variant={showAsImage ? "default" : "outline"}
            size="sm"
            onClick={() => setShowAsImage(!showAsImage)}
            title={showAsImage ? "Show raw data" : "Show as image"}
          >
            {showAsImage ? (
              <>
                <EyeOff className="h-4 w-4 mr-1" />
                Hide Image
              </>
            ) : (
              <>
                <Eye className="h-4 w-4 mr-1" />
                Show Image
              </>
            )}
          </Button>
        )}
        {(isImage || isProtobuf || isBinary) && rawBytes && (
          <Button
            variant="outline"
            size="sm"
            onClick={handleDownload}
            title={
              isImage
                ? "Download image"
                : isProtobuf
                  ? "Download raw protobuf (.pb)"
                  : "Download binary body"
            }
          >
            <Download className="h-4 w-4 mr-1" />
            Download
          </Button>
        )}
        {(isProtobuf || isBinary) && rawBytes && (
          <div className="inline-flex items-center rounded-md border border-border bg-muted/40 p-0.5">
            {isProtobuf && (
              <button
                type="button"
                onClick={() => setBinaryViewMode("decoded")}
                disabled={!protoResult?.ok}
                className={`px-2 py-0.5 text-xs rounded-sm font-medium transition-colors ${
                  activeBinaryMode === "decoded"
                    ? "bg-background text-foreground shadow-sm"
                    : "text-muted-foreground hover:text-foreground disabled:opacity-40"
                }`}
              >
                Decoded
              </button>
            )}
            <button
              type="button"
              onClick={() => setBinaryViewMode("hex")}
              className={`px-2 py-0.5 text-xs rounded-sm font-medium transition-colors ${
                activeBinaryMode === "hex"
                  ? "bg-background text-foreground shadow-sm"
                  : "text-muted-foreground hover:text-foreground"
              }`}
            >
              Hex
            </button>
            <button
              type="button"
              onClick={() => setBinaryViewMode("text")}
              className={`px-2 py-0.5 text-xs rounded-sm font-medium transition-colors ${
                activeBinaryMode === "text"
                  ? "bg-background text-foreground shadow-sm"
                  : "text-muted-foreground hover:text-foreground"
              }`}
            >
              Text
            </button>
          </div>
        )}
        {isJson && parsedJson && (
          <DropdownMenu>
            <DropdownMenuTrigger asChild>
              <Button
                variant={queryMode !== "none" ? "default" : "outline"}
                size="sm"
                title="JSON query tools"
              >
                <Terminal className="h-4 w-4 mr-1" />
                {queryMode === "none"
                  ? "JSON Tools"
                  : queryMode === "jsonpath"
                    ? "JSONPath"
                    : "JMESPath"}
                <ChevronDown className="h-3 w-3 ml-1" />
              </Button>
            </DropdownMenuTrigger>
            <DropdownMenuContent align="start">
              <DropdownMenuItem onClick={() => setQueryMode("none")}>
                None
              </DropdownMenuItem>
              <DropdownMenuItem
                onClick={() => {
                  setQueryMode("jsonpath");
                  setQueryString("");
                }}
              >
                JSONPath
                <span className="text-xs text-muted-foreground ml-2">
                  $.store.book[*].title
                </span>
              </DropdownMenuItem>
              <DropdownMenuItem
                onClick={() => {
                  setQueryMode("jmespath");
                  setQueryString("");
                }}
              >
                JMESPath
                <span className="text-xs text-muted-foreground ml-2">
                  store.book[*].title
                </span>
              </DropdownMenuItem>
            </DropdownMenuContent>
          </DropdownMenu>
        )}
        {!isImage && !isJson && (
          <div className="relative flex-1 max-w-xs">
            <Search className="absolute left-2 top-1/2 -translate-y-1/2 h-4 w-4 text-muted-foreground" />
            <Input
              placeholder="Search body..."
              className="pl-8 h-8"
              value={searchTerm}
              onChange={(e) => setSearchTerm(e.target.value)}
            />
          </div>
        )}
        {!isImage && !isJson && (
          <Button variant="ghost" size="sm" onClick={handleCopy}>
            <Copy className="h-4 w-4 mr-1" />
            Copy
          </Button>
        )}
      </div>

      {/* JSON Query Input */}
      {isJson && parsedJson && queryMode !== "none" && (
        <div className="flex items-center gap-2">
          <code className="text-xs text-muted-foreground font-mono shrink-0">
            {queryMode === "jsonpath" ? "$" : "@"}
          </code>
          <Input
            placeholder={
              queryMode === "jsonpath"
                ? "$.store.book[*].title"
                : "store.book[*].title"
            }
            className="h-8 font-mono text-sm"
            value={queryString}
            onChange={(e) => setQueryString(e.target.value)}
          />
          {queryResult.error && (
            <span className="text-xs text-destructive shrink-0 max-w-xs truncate">
              {queryResult.error}
            </span>
          )}
          <Button
            variant="ghost"
            size="sm"
            onClick={() => {
              setQueryMode("none");
              setQueryString("");
            }}
            title="Clear query"
          >
            <X className="h-4 w-4" />
          </Button>
        </div>
      )}

      {/* Body Content */}
      {isImage && showAsImage && imageDataUrl ? (
        <div className="space-y-2">
          <div className="border rounded-md p-4 bg-muted/30 flex items-center justify-center min-h-[100px]">
            {imageError ? (
              <p className="text-muted-foreground text-sm">
                Failed to render image. Try downloading instead.
              </p>
            ) : (
              <img
                src={imageDataUrl}
                alt="Response body"
                className="max-w-full max-h-[600px] object-contain rounded"
                onError={() => setImageError(true)}
              />
            )}
          </div>
          {rawBytes && (
            <p className="text-xs text-muted-foreground">
              {contentType} — {formatBytes(rawBytes.length)}
            </p>
          )}
        </div>
      ) : isProtobuf && activeBinaryMode === "decoded" && protoResult?.ok ? (
        <div className="space-y-1.5">
          <div className="text-[11px] text-muted-foreground">
            Schema-less Protobuf wire decode (field numbers &amp; values) —{" "}
            {rawBytes ? formatBytes(rawBytes.length) : ""}
          </div>
          <JsonView data={protoResult.data} />
        </div>
      ) : (isProtobuf || isBinary) && activeBinaryMode === "hex" ? (
        <div className="space-y-1.5">
          {isProtobuf && protoResult && !protoResult.ok && (
            <div className="text-xs text-warning bg-warning/10 border border-warning/30 rounded-md px-2.5 py-1.5">
              {protoResult.error}
            </div>
          )}
          <pre className="font-mono text-xs bg-muted p-3 rounded-md overflow-x-auto whitespace-pre leading-relaxed">
            {highlightBodyText(hexDump, searchTerm)}
          </pre>
        </div>
      ) : isJson && effectiveJson != null ? (
        <JsonView data={effectiveJson} />
      ) : isJson && queryResult.error ? (
        <pre className="font-mono text-sm bg-destructive/10 text-destructive p-3 rounded-md overflow-x-auto whitespace-pre-wrap break-all">
          {displayBody}
        </pre>
      ) : (
        <pre className="font-mono text-sm bg-muted p-3 rounded-md overflow-x-auto whitespace-pre-wrap break-all">
          {highlightBodyText(displayBody, searchTerm)}
        </pre>
      )}
    </div>
  );
}

function highlightBodyText(text: string, searchTerm: string): React.ReactNode {
  if (!searchTerm) return text;

  const parts = text.split(new RegExp(`(${escapeRegex(searchTerm)})`, "gi"));
  return parts.map((part, i) =>
    part.toLowerCase() === searchTerm.toLowerCase() ? (
      <mark key={i} className="bg-yellow-200 dark:bg-yellow-800 rounded px-0.5">
        {part}
      </mark>
    ) : (
      part
    ),
  );
}

function escapeRegex(str: string): string {
  return str.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
}

function shellEscapeSingle(str: string): string {
  return str.replace(/'/g, "'\\''");
}

function generateCurl(entry: TrafficEntry): string {
  const req = entry.request;
  let cmd = `curl -X '${shellEscapeSingle(req.method)}' '${shellEscapeSingle(req.url)}'`;

  for (const [key, value] of getHeaderEntries(req.headers, req.raw_headers)) {
    if (!["host", "content-length", "connection"].includes(key.toLowerCase())) {
      cmd += ` \\\n  -H '${shellEscapeSingle(key)}: ${shellEscapeSingle(value)}'`;
    }
  }

  if (req.body) {
    cmd += ` \\\n  -d '${shellEscapeSingle(req.body)}'`;
  }

  return cmd;
}

function generateHttpie(entry: TrafficEntry): string {
  const req = entry.request;
  let cmd = `http '${shellEscapeSingle(req.method)}' '${shellEscapeSingle(req.url)}'`;

  for (const [key, value] of getHeaderEntries(req.headers, req.raw_headers)) {
    if (!["host", "content-length", "connection"].includes(key.toLowerCase())) {
      cmd += ` \\\n  '${shellEscapeSingle(key)}: ${shellEscapeSingle(value)}'`;
    }
  }

  if (req.body) {
    try {
      const json = JSON.parse(req.body);
      for (const [key, value] of Object.entries(json)) {
        cmd += ` \\\n  '${shellEscapeSingle(key)}:=${shellEscapeSingle(JSON.stringify(value))}'`;
      }
    } catch {
      cmd += ` \\\n  <<< '${shellEscapeSingle(req.body)}'`;
    }
  }

  return cmd;
}

function generateFetch(entry: TrafficEntry): string {
  const req = entry.request;
  const headers: Record<string, string> = {};

  for (const [key, value] of Object.entries(req.headers)) {
    if (!["host", "content-length", "connection"].includes(key.toLowerCase())) {
      headers[key] = value;
    }
  }

  const options: Record<string, unknown> = {
    method: req.method,
    headers,
  };

  if (req.body) {
    options.body = req.body;
  }

  return `fetch(${JSON.stringify(req.url)}, ${JSON.stringify(options, null, 2)})
  .then(response => response.json())
  .then(data => console.log(data))
  .catch(error => console.error('Error:', error));`;
}

function generateWget(entry: TrafficEntry): string {
  const req = entry.request;
  let cmd = `wget --method='${shellEscapeSingle(req.method)}' '${shellEscapeSingle(req.url)}'`;

  for (const [key, value] of getHeaderEntries(req.headers, req.raw_headers)) {
    if (!["host", "content-length", "connection"].includes(key.toLowerCase())) {
      cmd += ` \\\n  --header='${shellEscapeSingle(key)}: ${shellEscapeSingle(value)}'`;
    }
  }

  if (req.body) {
    cmd += ` \\\n  --body-data='${shellEscapeSingle(req.body)}'`;
  }

  cmd += " -O -";

  return cmd;
}

function generateHAR(entry: TrafficEntry): string {
  const har = {
    log: {
      version: "1.2",
      creator: { name: "Madhyamas", version: "0.1.0" },
      entries: [
        {
          startedDateTime: new Date(entry.timestamp).toISOString(),
          request: {
            method: entry.request.method,
            url: entry.request.url,
            httpVersion: entry.request.http_version || "HTTP/1.1",
            headers: getHeaderEntries(
              entry.request.headers,
              entry.request.raw_headers,
            ).map(([name, value]) => ({
              name,
              value,
            })),
            queryString: [],
            postData: entry.request.body
              ? {
                  mimeType: entry.request.content_type || "text/plain",
                  text: entry.request.body,
                }
              : undefined,
            headersSize: -1,
            bodySize: entry.request.body?.length || 0,
          },
          response: entry.response
            ? {
                status: entry.response.status_code,
                statusText: entry.response.status_message || "",
                httpVersion: entry.response.http_version || "HTTP/1.1",
                headers: getHeaderEntries(
                  entry.response.headers,
                  entry.response.raw_headers,
                ).map(([name, value]) => ({
                  name,
                  value,
                })),
                content: {
                  size: entry.response.body?.length || 0,
                  mimeType: entry.response.content_type || "text/plain",
                  text: entry.response.body || "",
                },
                headersSize: -1,
                bodySize: entry.response.body?.length || 0,
              }
            : undefined,
          time: entry.response?.duration_ms || 0,
        },
      ],
    },
  };

  return JSON.stringify(har, null, 2);
}
