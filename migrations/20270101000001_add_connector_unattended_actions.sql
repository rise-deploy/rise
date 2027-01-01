-- Actions a connector may take without asking the user each time (ADR-0007
-- §7.1), by name: `cli-login`, `delete`. Empty: every such action waits for a
-- confirmation in the browser.
ALTER TABLE connector_grants
    ADD COLUMN unattended TEXT[] NOT NULL DEFAULT '{}';
