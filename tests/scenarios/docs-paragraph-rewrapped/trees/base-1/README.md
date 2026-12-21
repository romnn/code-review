# harborlog

harborlog keeps a log of every vessel that enters or leaves a harbor, from the AIS messages
the harbor's receiver picks up, and answers questions such as which vessels were moored on a
given night or how long a vessel stayed. It stores the log in a single SQLite file, so a
harbor office can back it up by copying one file.

## Running it

Point it at the receiver's NMEA feed and a log file:

```sh
harborlog --feed tcp://receiver.local:10110 --log harbor.sqlite
```
