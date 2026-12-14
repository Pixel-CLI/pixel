**daemon:** Repeated `status` calls reuse the number of history hunks containing text until the database changes. This avoids rereading all diff text on a warm daemon.
