**FREE
// READE and READPE whose next record's key does not match, and where the
// file is after each kind of end of file: a CHAIN that finds no record
// leaves the file where it was (native239), so a read after it shows that
// place (GN58PF of native58, its rows: 1 1 Alpha, 1 2 Beta, 1 3 Gamma,
// 2 1 Delta, 3 1 Echo).
ctl-opt dftactgrp(*no);
dcl-f GN58PF keyed;
dcl-s kOrd zoned(3 : 0);
dcl-s kNo zoned(3 : 0) inz(0);

// A. Right after the open: READE of key 2 (the next record is 1 1).
kOrd = 2;
reade kOrd GN58PF;
show('A READE2');
chain kNo GN58PF;
read GN58PF;
show('A CH READ');

// B. On 1 1: READE of key 2 (the next record is 1 2).
setll *loval GN58PF;
read GN58PF;
reade kOrd GN58PF;
show('B READE2');
chain kNo GN58PF;
read GN58PF;
show('B CH READ');

// C. READE of key 1 to its end (the next record is 2 1).
kOrd = 1;
setll kOrd GN58PF;
reade kOrd GN58PF;
dow not %eof(GN58PF);
  reade kOrd GN58PF;
enddo;
chain kNo GN58PF;
read GN58PF;
show('C CH READ');
setll kOrd GN58PF;
reade kOrd GN58PF;
dow not %eof(GN58PF);
  reade kOrd GN58PF;
enddo;
chain kNo GN58PF;
readp GN58PF;
show('C CH READP');

// D. READE of key 3 to the end of the file.
kOrd = 3;
setll kOrd GN58PF;
reade kOrd GN58PF;
reade kOrd GN58PF;
show('D READE');
chain kNo GN58PF;
readp GN58PF;
show('D CH READP');

// E. On 1 3: READPE of key 2 (the record before is 1 2).
kOrd = 1;
setgt kOrd GN58PF;
readp GN58PF;
kOrd = 2;
readpe kOrd GN58PF;
show('E READPE2');
chain kNo GN58PF;
readp GN58PF;
show('E CH READP');

// F. READPE of key 1 to its start (no record before).
kOrd = 1;
setgt kOrd GN58PF;
readpe kOrd GN58PF;
dow not %eof(GN58PF);
  readpe kOrd GN58PF;
enddo;
chain kNo GN58PF;
read GN58PF;
show('F CH READ');

// G. READPE of key 2 to its start (the record before is 1 3).
kOrd = 2;
setgt kOrd GN58PF;
readpe kOrd GN58PF;
dow not %eof(GN58PF);
  readpe kOrd GN58PF;
enddo;
chain kNo GN58PF;
read GN58PF;
show('G CH READ');
setgt kOrd GN58PF;
readpe kOrd GN58PF;
dow not %eof(GN58PF);
  readpe kOrd GN58PF;
enddo;
chain kNo GN58PF;
readp GN58PF;
show('G CH READP');

// H. READ and READP to the end and the start, then a CHAIN that finds no
// record.
setll *loval GN58PF;
read GN58PF;
dow not %eof(GN58PF);
  read GN58PF;
enddo;
chain kNo GN58PF;
readp GN58PF;
show('H READ CH READP');
setll *hival GN58PF;
readp GN58PF;
dow not %eof(GN58PF);
  readp GN58PF;
enddo;
chain kNo GN58PF;
read GN58PF;
show('H READP CH READ');

// I. SETLL to a key, then READE of another key (the next record is 2 1).
kOrd = 2;
setll kOrd GN58PF;
kOrd = 3;
reade kOrd GN58PF;
show('I READE3');
chain kNo GN58PF;
read GN58PF;
show('I CH READ');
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
