-- The table for Parquet files written by aero1553 decode --format parquet
-- --parquet-profile iceberg (tablekit profile iceberg-lakehouse-v1) whose TIME_STAMP is a count:
-- the files whose aero1553.time_stamp footer key is one of irig-us-of-year, freerun-us, standard-ticks.
CREATE TABLE IF NOT EXISTS "lake"."flight_7"."bus_a" (
  "time_stamp" BIGINT COMMENT 'record time as the count of the recording clock; its unit is named by the aero1553.time_stamp footer key of the file',
  "rt" INTEGER COMMENT 'remote terminal address, 0-31; null for a spurious record',
  "msg" VARCHAR COMMENT 'subaddress and direction, e.g. 11R; null for a spurious record',
  "wd01" INTEGER COMMENT 'data word 1; null past the word count of the message',
  "wd02" INTEGER COMMENT 'data word 2; null past the word count of the message',
  "wd03" INTEGER COMMENT 'data word 3; null past the word count of the message',
  "wd04" INTEGER COMMENT 'data word 4; null past the word count of the message',
  "wd05" INTEGER COMMENT 'data word 5; null past the word count of the message',
  "wd06" INTEGER COMMENT 'data word 6; null past the word count of the message',
  "wd07" INTEGER COMMENT 'data word 7; null past the word count of the message',
  "wd08" INTEGER COMMENT 'data word 8; null past the word count of the message',
  "wd09" INTEGER COMMENT 'data word 9; null past the word count of the message',
  "wd10" INTEGER COMMENT 'data word 10; null past the word count of the message',
  "wd11" INTEGER COMMENT 'data word 11; null past the word count of the message',
  "wd12" INTEGER COMMENT 'data word 12; null past the word count of the message',
  "wd13" INTEGER COMMENT 'data word 13; null past the word count of the message',
  "wd14" INTEGER COMMENT 'data word 14; null past the word count of the message',
  "wd15" INTEGER COMMENT 'data word 15; null past the word count of the message',
  "wd16" INTEGER COMMENT 'data word 16; null past the word count of the message',
  "wd17" INTEGER COMMENT 'data word 17; null past the word count of the message',
  "wd18" INTEGER COMMENT 'data word 18; null past the word count of the message',
  "wd19" INTEGER COMMENT 'data word 19; null past the word count of the message',
  "wd20" INTEGER COMMENT 'data word 20; null past the word count of the message',
  "wd21" INTEGER COMMENT 'data word 21; null past the word count of the message',
  "wd22" INTEGER COMMENT 'data word 22; null past the word count of the message',
  "wd23" INTEGER COMMENT 'data word 23; null past the word count of the message',
  "wd24" INTEGER COMMENT 'data word 24; null past the word count of the message',
  "wd25" INTEGER COMMENT 'data word 25; null past the word count of the message',
  "wd26" INTEGER COMMENT 'data word 26; null past the word count of the message',
  "wd27" INTEGER COMMENT 'data word 27; null past the word count of the message',
  "wd28" INTEGER COMMENT 'data word 28; null past the word count of the message',
  "wd29" INTEGER COMMENT 'data word 29; null past the word count of the message',
  "wd30" INTEGER COMMENT 'data word 30; null past the word count of the message',
  "wd31" INTEGER COMMENT 'data word 31; null past the word count of the message',
  "wd32" INTEGER COMMENT 'data word 32; null past the word count of the message',
  "stat" INTEGER COMMENT 'status word; null when the message has none',
  "cmd" INTEGER COMMENT 'command word; null for a spurious record',
  "mux" VARCHAR COMMENT 'recorder label, from the input file name or --mux-value',
  "term_name" VARCHAR COMMENT 'vendor column, always null',
  "bus" VARCHAR COMMENT 'bus, A or B',
  "delta" DOUBLE COMMENT 'seconds since the previous message with the same RT and MSG',
  "im_gap" VARCHAR COMMENT 'vendor column, always null',
  "rcv_gap" VARCHAR COMMENT 'vendor column, always null',
  "xmt_gap" VARCHAR COMMENT 'vendor column, always null',
  "error" VARCHAR COMMENT 'ERROR or SPURIOUS; null for a clean record',
  "error_code" INTEGER COMMENT 'DDC or decoder-assigned error code; null for a clean record'
)
COMMENT 'MIL-STD-1553 records decoded by aero1553'
WITH (format = 'PARQUET');
-- Iceberg reads only the files registered with the table. Register each directory
-- of files written with --parquet-profile iceberg:
-- ALTER TABLE "lake"."flight_7"."bus_a" EXECUTE add_files(location => '<directory>', format => 'PARQUET');
