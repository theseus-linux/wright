-- A NULL means that the previous installer did not record how it obtained
-- this artifact. Never infer its source from today's configured repositories.
ALTER TABLE parts ADD COLUMN part_source TEXT CHECK(part_source IS NULL OR json_valid(part_source));
