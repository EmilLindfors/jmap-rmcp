-- Where whats_new left off, per user, mail account and checkpoint name.
CREATE TABLE checkpoints (
    user_id    TEXT NOT NULL,
    account    TEXT NOT NULL,
    name       TEXT NOT NULL,
    data       TEXT NOT NULL,
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (user_id, account, name)
);
