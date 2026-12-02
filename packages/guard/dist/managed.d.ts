/**
 * Managed Guard Client — OPA/LaunchDarkly-style rule management.
 *
 * Fetches rule bundles from Savants cloud on startup.
 * Evaluates guards locally (zero network latency per check).
 * Reports events in batches (async, non-blocking).
 * Polls for rule changes (ETag-based, 304 on no change).
 */
import type { ASTNode } from './types.js';
export interface ManagedOptions {
    apiKey: string;
    apiUrl?: string;
    pollInterval?: number;
    batchSize?: number;
    batchInterval?: number;
}
export interface BundleRule {
    id: string;
    dsl: string;
    ast_json: string;
    priority: number;
}
export interface RuleBundle {
    version: number;
    hash: string;
    rules: BundleRule[];
    updated_at: string;
}
export interface ParsedManagedRule {
    id: string;
    dsl: string;
    condition: ASTNode;
    action: string;
    priority: number;
}
export interface GuardEvent {
    context_hash: string;
    action?: string;
    tool?: string;
    result: string;
    matched_rule?: string;
    bundle_version?: number;
    timestamp: string;
}
export declare class ManagedGuardClient {
    private apiUrl;
    private apiKey;
    private pollInterval;
    private batchSize;
    private batchInterval;
    private currentHash;
    private bundleVersion;
    private pollTimer;
    private flushTimer;
    private eventQueue;
    constructor(options: ManagedOptions);
    /**
     * Fetch the rule bundle from the cloud. Returns parsed rules.
     */
    fetchBundle(): Promise<ParsedManagedRule[]>;
    /**
     * Start polling for rule changes.
     * Calls onUpdate when new rules are available.
     */
    startPolling(onUpdate: (rules: ParsedManagedRule[]) => void): void;
    /**
     * Stop polling.
     */
    stopPolling(): void;
    /**
     * Queue a guard evaluation event.
     * Flushes automatically when batch is full.
     */
    reportEvent(event: Omit<GuardEvent, "bundle_version">): void;
    /**
     * Start the periodic flush timer.
     */
    startFlushing(): void;
    /**
     * Flush all queued events to the cloud.
     */
    flush(): Promise<void>;
    /**
     * Stop polling + flush remaining events.
     */
    close(): Promise<void>;
}
