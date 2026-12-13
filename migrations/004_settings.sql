-- Server-wide values, such as a check that every instance uses the same master key.
CREATE TABLE settings (
    name  TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
