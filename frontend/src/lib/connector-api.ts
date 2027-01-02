// Typed client for the MCP connector's consent and Connected apps APIs
// (ADR-0007). Requests go through the shared `api.request`, which carries
// the session cookie and turns error responses into `ApiError`s.
import { api } from './api';
import type { AccessRequest, Grant, Preset } from '../features/device-access-editor';

/** A client as Rise identifies it. */
export interface ConnectorClient {
    client_id: string;
    name: string;
    /** The host serves the client's metadata document, so it vouches for the name. */
    verified: boolean;
    /** The verified host, or the host it redirects to when unverified. */
    host: string;
}

/** A pending `/oauth/authorize`, as the consent page shows it. */
export interface ConnectionRequest {
    id: string;
    client: ConnectorClient;
    redirect_uri: string;
    requested_access: AccessRequest;
    created_at: string;
    expires_at: string;
    /** The session is too old to approve: sign in again first. */
    reauth_required: boolean;
    grant_idle_expiry_days: number;
    grant_absolute_expiry_days: number;
}

/** What a connected app may do without a confirmation each time. */
export type Unattended = 'cli-login' | 'delete';

export interface ConnectionDecision {
    access: AccessRequest;
    /** The preset on projects the connector creates; absent, it may not create projects. */
    create_projects?: Preset;
    /** The most a CLI login it approves may hold (`full` or a preset); absent, none. */
    cli_login?: string;
    unattended?: Unattended[];
}

/** A connected app on the profile page. */
export interface ConnectorGrant {
    id: string;
    client: ConnectorClient;
    access: AccessRequest;
    create_projects: string | null;
    cli_login: string | null;
    unattended: Unattended[];
    created_at: string;
    last_used_at: string;
    expires_at: string;
}

interface Requester {
    request(endpoint: string, options?: RequestInit): Promise<unknown>;
}

const client = api as unknown as Requester;

export async function getConnectionRequest(id: string): Promise<ConnectionRequest> {
    return (await client.request(`/connector/requests/${encodeURIComponent(id)}`)) as ConnectionRequest;
}

/** Approve; resolves to the URL to send the browser back to the client. */
export async function approveConnection(id: string, decision: ConnectionDecision): Promise<string> {
    const response = (await client.request(`/connector/requests/${encodeURIComponent(id)}/approve`, {
        method: 'POST',
        body: JSON.stringify(decision),
    })) as { redirect_url: string };
    return response.redirect_url;
}

/** Deny; resolves to the URL that tells the client so. */
export async function denyConnection(id: string): Promise<string> {
    const response = (await client.request(`/connector/requests/${encodeURIComponent(id)}/deny`, {
        method: 'POST',
    })) as { redirect_url: string };
    return response.redirect_url;
}

export type ConnectorAction =
    | { kind: 'cli_login'; user_code: string }
    | { kind: 'secret_input'; project: string; key: string; environment?: string }
    | { kind: 'delete_project'; project: string }
    | { kind: 'delete_environment'; project: string; environment: string }
    | {
          kind: 'create_service_account';
          project: string;
          issuer_url: string;
          claims: Record<string, string>;
          allowed_environments?: string[];
      }
    | { kind: 'request_access'; grants?: Grant[]; cli_login?: string; unattended?: Unattended[]; reason: string }
    | {
          kind: 'update_service_account';
          project: string;
          service_account: string;
          issuer_url?: string;
          claims?: Record<string, string>;
          allowed_environments?: string[];
      };

/** An action a connected app asks the user to confirm. */
export interface ConnectorConfirmation {
    id: string;
    client: ConnectorClient;
    action: ConnectorAction;
    status: 'pending' | 'executing' | 'confirmed' | 'failed' | 'denied';
    outcome?: string;
    expires_at: string;
    reauth_required: boolean;
    cli_login?: {
        client_name?: string;
        client_ip?: string;
        requested_at: string;
        access?: AccessRequest;
        problem?: string;
    };
    /** What the app holds now, for `request_access`. */
    current_access?: {
        access: AccessRequest;
        cli_login: string | null;
        unattended: Unattended[];
        /** What it may do without asking once this is confirmed. */
        unattended_after: Unattended[];
    };
}

export interface ConfirmationResult {
    id: string;
    status: string;
    outcome?: string;
}

export async function getConfirmation(id: string): Promise<ConnectorConfirmation> {
    return (await client.request(`/connector/confirmations/${encodeURIComponent(id)}`)) as ConnectorConfirmation;
}

export async function confirmAction(id: string, value?: string): Promise<ConfirmationResult> {
    return (await client.request(`/connector/confirmations/${encodeURIComponent(id)}/confirm`, {
        method: 'POST',
        body: JSON.stringify(value === undefined ? {} : { value }),
    })) as ConfirmationResult;
}

export async function denyAction(id: string): Promise<ConfirmationResult> {
    return (await client.request(`/connector/confirmations/${encodeURIComponent(id)}/deny`, {
        method: 'POST',
    })) as ConfirmationResult;
}

export async function listConnectorGrants(): Promise<ConnectorGrant[]> {
    return ((await client.request('/connector/grants')) as ConnectorGrant[] | null) ?? [];
}

export async function revokeConnectorGrant(id: string): Promise<void> {
    await client.request(`/connector/grants/${encodeURIComponent(id)}`, { method: 'DELETE' });
}
