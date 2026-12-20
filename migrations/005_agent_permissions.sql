-- The agents a person allowed to work in a mailbox. A mailbox is named by its address and the
-- issuer of its mail server, so for one agent the two name at most one account.
CREATE TABLE agent_permissions (
    agent_issuer  TEXT NOT NULL,
    agent_subject TEXT NOT NULL,
    mail_issuer   TEXT NOT NULL,
    email         TEXT NOT NULL,
    account_id    TEXT NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    created_at    INTEGER NOT NULL,
    PRIMARY KEY (agent_issuer, agent_subject, mail_issuer, email)
);

CREATE INDEX agent_permissions_account ON agent_permissions (account_id);
