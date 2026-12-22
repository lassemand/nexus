-- The instant up to which the announcements have been served to an order-limit
-- run (NEX-366): the next run's input holds only those published after it.
-- Set to the enable-run's start the first time, then to each launched run's
-- input time.
ALTER TABLE order_companies
    ADD COLUMN limits_input_through TIMESTAMPTZ;
