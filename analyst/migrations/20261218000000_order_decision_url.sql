-- The release's MFN URL (SpecialEvent.url), so the "Order announcements"
-- dashboard can link each decision to its release (NEX-353). NULL for rows
-- stored before it, and when the event carried no URL.
ALTER TABLE order_decisions ADD COLUMN url TEXT;
