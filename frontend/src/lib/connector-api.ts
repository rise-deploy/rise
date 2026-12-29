// Typed client for the MCP connector's consent and Connected apps APIs
// (ADR-0007). Requests go through the shared `api.request`, which carries
// the session cookie and turns error responses into `ApiError`s.
import { api } from './api';
import type { AccessRequest, Preset } from '../features/device-access-editor';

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

export interface ConnectionDecision {
    access: AccessRequest;
    /** The preset on projects the connector creates; absent, it may not create projects. */
    create_projects?: Preset;
    /** The most a CLI login it approves may hold (`full` or a preset); absent, none. */
    cli_login?: string;
}

/** A connected app on the profile page. */
export interface ConnectorGrant {
    id: string;
    client: ConnectorClient;
    access: AccessRequest;
    create_projects: string | null;
    cli_login: string | null;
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

export async function listConnectorGrants(): Promise<ConnectorGrant[]> {
    return ((await client.request('/connector/grants')) as ConnectorGrant[] | null) ?? [];
}

export async function revokeConnectorGrant(id: string): Promise<void> {
    await client.request(`/connector/grants/${encodeURIComponent(id)}`, { method: 'DELETE' });
}
