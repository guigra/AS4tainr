**FREE
// CHAIN that finds no record, then a read (GN58PF of native58, its rows:
// 1 1 Alpha, 1 2 Beta, 1 3 Gamma, 2 1 Delta, 3 1 Echo): a missing key
// before the first record, between records and after the last, then
// READ, READP, READE and READPE.
ctl-opt dftactgrp(*no);
dcl-f GN58PF keyed;
dcl-s kOrd zoned(3 : 0);
dcl-s kLin packed(3 : 0);

kOrd = 0;
chain kOrd GN58PF;
read GN58PF;
show('LOW READ');
chain kOrd GN58PF;
readp GN58PF;
show('LOW READP');

kOrd = 1;
kLin = 5;
chain (kOrd : kLin) GN58PF;
read GN58PF;
show('MID READ');
chain (kOrd : kLin) GN58PF;
readp GN58PF;
show('MID READP');
chain (kOrd : kLin) GN58PF;
kOrd = 2;
reade kOrd GN58PF;
show('MID READE');
kOrd = 1;
chain (kOrd : kLin) GN58PF;
readpe kOrd GN58PF;
show('MID READPE');
chain (kOrd : kLin) GN58PF;
read GN58PF;
read GN58PF;
show('MID READ2');

kOrd = 9;
chain kOrd GN58PF;
read GN58PF;
show('HIGH READ');
chain kOrd GN58PF;
readp GN58PF;
show('HIGH READP');
chain kOrd GN58PF;
readp GN58PF;
readp GN58PF;
show('HIGH READP2');

// A CHAIN that finds a record, then one that does not: READ.
kOrd = 2;
chain kOrd GN58PF;
kOrd = 0;
chain kOrd GN58PF;
read GN58PF;
show('AFTER FOUND READ');
*inlr = *on;

dcl-proc show;
  dcl-pi *n;
    label varchar(20) const;
  end-pi;
  if %eof(GN58PF);
    say(label + ' EOF');
  else;
    say(label + ' ' + %char(ORD) + ' ' + %char(LIN));
  endif;
end-proc;

dcl-proc say;
  dcl-pi *n;
    text varchar(200) const;
  end-pi;
  dcl-s wbuf varchar(200);
  wbuf = text;
  exec sql call qsys2.ifs_write_utf8(path_name => 'gn1.out', line => :wbuf,
                                     overwrite => 'APPEND', end_of_line => 'LF');
end-proc;
