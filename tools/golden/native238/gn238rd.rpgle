**FREE
// Reads after an end of file other than READE's (GN58PF of native58, its
// rows: 1 1 Alpha, 1 2 Beta, 1 3 Gamma, 2 1 Delta, 3 1 Echo): what the
// next read finds before the file is positioned again, and after.
ctl-opt dftactgrp(*no);
dcl-f GN58PF keyed;
dcl-s kOrd zoned(3 : 0);

// A. READ to the end, then READ, READP, READE and READPE.
setll *loval GN58PF;
read GN58PF;
dow not %eof(GN58PF);
  read GN58PF;
enddo;
show('A READ');
read GN58PF;
show('A READ2');
setll *loval GN58PF;
read GN58PF;
dow not %eof(GN58PF);
  read GN58PF;
enddo;
readp GN58PF;
show('A READP');
setll *loval GN58PF;
read GN58PF;
dow not %eof(GN58PF);
  read GN58PF;
enddo;
kOrd = 3;
reade kOrd GN58PF;
show('A READE');
setll *loval GN58PF;
read GN58PF;
dow not %eof(GN58PF);
  read GN58PF;
enddo;
readpe kOrd GN58PF;
show('A READPE');

// B. READP to the start, then READP, READ, READE and READPE.
setll *hival GN58PF;
readp GN58PF;
dow not %eof(GN58PF);
  readp GN58PF;
enddo;
show('B READP');
readp GN58PF;
show('B READP2');
setll *hival GN58PF;
readp GN58PF;
dow not %eof(GN58PF);
  readp GN58PF;
enddo;
read GN58PF;
show('B READ');
setll *hival GN58PF;
readp GN58PF;
dow not %eof(GN58PF);
  readp GN58PF;
enddo;
kOrd = 1;
reade kOrd GN58PF;
show('B READE');
setll *hival GN58PF;
readp GN58PF;
dow not %eof(GN58PF);
  readp GN58PF;
enddo;
readpe kOrd GN58PF;
show('B READPE');

// C. READPE to the start of key 1's records, then READPE, READP, READ
// and READE.
kOrd = 1;
setgt kOrd GN58PF;
readpe kOrd GN58PF;
dow not %eof(GN58PF);
  readpe kOrd GN58PF;
enddo;
show('C READPE');
readpe kOrd GN58PF;
show('C READPE2');
setgt kOrd GN58PF;
readpe kOrd GN58PF;
dow not %eof(GN58PF);
  readpe kOrd GN58PF;
enddo;
readp GN58PF;
show('C READP');
setgt kOrd GN58PF;
readpe kOrd GN58PF;
dow not %eof(GN58PF);
  readpe kOrd GN58PF;
enddo;
read GN58PF;
show('C READ');
setgt kOrd GN58PF;
readpe kOrd GN58PF;
dow not %eof(GN58PF);
  readpe kOrd GN58PF;
enddo;
reade kOrd GN58PF;
show('C READE');

// D. READE to the end of key 1's records, then READE with the same key,
// READE with another key, and READP.
kOrd = 1;
setll kOrd GN58PF;
reade kOrd GN58PF;
dow not %eof(GN58PF);
  reade kOrd GN58PF;
enddo;
reade kOrd GN58PF;
show('D READE');
kOrd = 2;
reade kOrd GN58PF;
show('D READE2');
kOrd = 1;
setll kOrd GN58PF;
reade kOrd GN58PF;
dow not %eof(GN58PF);
  reade kOrd GN58PF;
enddo;
readp GN58PF;
show('D READP');

// E. After READ's end of file: SETLL, SETGT and CHAIN position the file
// again.
setll *loval GN58PF;
read GN58PF;
dow not %eof(GN58PF);
  read GN58PF;
enddo;
kOrd = 2;
setll kOrd GN58PF;
read GN58PF;
show('E SETLL READ');
setll *loval GN58PF;
read GN58PF;
dow not %eof(GN58PF);
  read GN58PF;
enddo;
setgt kOrd GN58PF;
readp GN58PF;
show('E SETGT READP');
setll *loval GN58PF;
read GN58PF;
dow not %eof(GN58PF);
  read GN58PF;
enddo;
chain kOrd GN58PF;
read GN58PF;
show('E CHAIN READ');

// F. CHAIN that finds no record, then READ and READP.
kOrd = 9;
chain kOrd GN58PF;
read GN58PF;
show('F READ');
chain kOrd GN58PF;
readp GN58PF;
show('F READP');
kOrd = 0;
chain kOrd GN58PF;
read GN58PF;
show('F READ0');
*inlr = *on;

// What the last read found: a record, or end of file.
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
