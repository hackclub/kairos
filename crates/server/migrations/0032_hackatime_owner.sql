-- One Hackatime account takes the time of one person.
CREATE UNIQUE INDEX hackatime_links_account ON hackatime_links (hackatime_user_id);
