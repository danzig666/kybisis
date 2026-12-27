# Kybisis

**Experimental. Do not use it for real data.** The protocol will change without a way to convert what is stored.

## You need

An address with HTTPS that leads to this app, such as `https://sync.example.org`. Apps connect to it
directly, without signing in to Home Assistant. This app does no HTTPS itself. Use a proxy or a tunnel that also runs
as an app, and send it to `http://<host name of this app>:8787`. The host name is on this app's information page.

The proxy has to pass on path, query and headers unchanged, not cache, and wait at least 60 seconds for an
answer. It also has to set `X-Forwarded-For` to the address of the visitor.

## Set up

1. Enter the address and a password of your choice under **Configuration**, and start the app.
2. Enter the address in the sync settings of an app that uses Kybisis. The first device asks for the password. All
   others then connect to that one.

Without a password, open this app's page and press **Make a link**. It replaces the password once.

## Backups

Home Assistant's backups have everything. The app stops for a moment while they are made. After you restore one,
every vault can be read but not changed, until one of its administrators confirms it: the backup can be older than
what the devices have. The devices then send again what it lacks.

**A device that you removed after the backup was made** can read what the backup contains again, until an
administrator confirms. It cannot change anything. Confirm soon, and remove it once more. On a server without Home
Assistant this does not happen, because what it knows about removed devices survives a restore. Home Assistant
deletes everything the app has before it puts back a backup.

The app also makes daily copies of its own. They are in the same place, so they only help if the database is
damaged. They do not replace backups on another machine.

If you put back an image of the whole machine, the app cannot know that. Restore this app from a backup of Home
Assistant afterwards.
