-- Tag-routed library roots per instance (MED-111): a JSON array of
-- {"tag": "...", "library_path": "..."}. A title carrying a routed arr tag is
-- linked under that route's root instead of the instance's library_path.
ALTER TABLE instances ADD COLUMN library_routes TEXT NOT NULL DEFAULT '[]';
