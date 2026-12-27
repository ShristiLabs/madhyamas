export interface RequestData {
  method: HttpMethod
  url: string
  host: string
  path: string
  headers: Record<string, string>
  /** Lossless ordered header list, populated when duplicate header names exist. */
  raw_headers?: [string, string][]
  body?: string
  content_type?: string
  /** HTTP protocol version negotiated with the proxy (e.g. "HTTP/1.1", "HTTP/2"). */
  http_version?: string
}

export interface ResponseTiming {
  /** Queueing / stalled time inside the proxy before dispatching upstream
   *  (block list, rewrites, request scripts/plugins, mock and breakpoint checks). */
  prep_ms: number
  /** Simulated latency added by the configured throttle profile. */
  throttle_ms: number
  /** DNS lookup time resolving the domain name into an IP address. */
  dns_ms?: number
  /** Initial connection (TCP handshake) time. */
  tcp_ms?: number
  /** SSL / TLS handshake time for HTTPS connections. */
  tls_ms?: number
  /** Time taken transmitting the HTTP request headers and body. */
  request_sent_ms?: number
  /** Waiting for server response (TTFB) — network RTT + backend processing
   *  until response headers arrive. */
  waiting_ms: number
  /** Time spent downloading the complete upstream response body. */
  download_ms: number
  /** Post-response pipeline processing (rewrites, scripts/plugins, breakpoints). */
  processing_ms: number
  /** Whether a pooled keep-alive / HTTP/2 connection was reused. */
  conn_reused?: boolean
  /** Total time a streaming response (SSE/NDJSON) stayed open before closing. */
  stream_duration_ms?: number
  /** Whether the response was relayed incrementally as a stream. */
  streaming: boolean
}

export interface ResponseData {
  status_code: number
  status_message?: string
  headers: Record<string, string>
  /** Lossless ordered header list, populated when duplicate header names exist. */
  raw_headers?: [string, string][]
  body?: string
  content_type?: string
  duration_ms: number
  /** HTTP protocol version of the response (e.g. "HTTP/1.1", "HTTP/2"). */
  http_version?: string
  /** Optional per-phase timing breakdown captured by the proxy pipeline. */
  timing?: ResponseTiming
}

export interface TrafficEntry {
  id: string
  session_id: string
  request: RequestData
  response?: ResponseData
  timestamp: string
  modified: boolean
  notes?: string
  /** Total request size in bytes (headers + body). */
  request_size?: number
  /** Total response size in bytes (headers + body), if a response was received. */
  response_size?: number
  /** Whether this connection was SSL-passed-through (not intercepted). */
  is_passthrough?: boolean
  /** Whether at least one script ran on this request (on_request or
   *  on_response hook).  Set by the proxy pipeline. */
  script_intercepted?: boolean
  /** Device the capturing connection was attributed to (enterprise
   *  device credentials); null for unattributed entries. */
  device_id?: string | null
}

export type HttpMethod = 'GET' | 'POST' | 'PUT' | 'PATCH' | 'DELETE' | 'HEAD' | 'OPTIONS' | 'CONNECT' | 'TRACE'

export interface TrafficFilter {
  url?: string
  method?: HttpMethod
  statusCode?: string
  limit?: number
  offset?: number
  search?: string
  minDuration?: number
  maxDuration?: number
  host?: string
  contentType?: string
  fileType?: string
  header?: string
  cookie?: string
  /** Device id filter (enterprise device credentials): scopes the query
   *  server-side to entries attributed to this device. */
  device?: string
}

export interface Session {
  id: string
  name?: string
  created_at: string
  updated_at: string
}

export interface FocusHost {
  id: string
  pattern: string
  created_at: string
}
