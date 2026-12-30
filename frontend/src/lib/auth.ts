import { CONFIG } from './config';

export async function login(): Promise<void> {
  const returnUrl = encodeURIComponent(window.location.href);
  window.location.href = `${CONFIG.backendUrl}/api/v1/auth/signin/start?rd=${returnUrl}`;
}

/** Marks the return from a sign-in a page started, so it never loops. */
export const REAUTH_MARKER = 'reauth';

/** Shown when a page needs a fresh sign-in and the round-trip did not give it one. */
export const REAUTH_FAILED = 'Rise could not confirm a recent sign-in. Sign out and sign in again.';

/**
 * Send the user through the sign-in and back to this page with `params`
 * added, once: false when this page already is the return from one.
 */
export function signInAgain(params: Record<string, string> = {}): boolean {
  const url = new URL(window.location.href);
  if (url.searchParams.has(REAUTH_MARKER)) return false;
  for (const [key, value] of Object.entries(params)) url.searchParams.set(key, value);
  url.searchParams.set(REAUTH_MARKER, '1');
  window.location.href = `${CONFIG.backendUrl}/api/v1/auth/signin/start?rd=${encodeURIComponent(url.toString())}`;
  return true;
}

export async function logout(): Promise<void> {
  try {
    await fetch(`${CONFIG.backendUrl}/api/v1/auth/logout`, {
      method: 'GET',
      credentials: 'include'
    });
  } catch {
    // Best-effort logout.
  }
  window.location.href = '/';
}
