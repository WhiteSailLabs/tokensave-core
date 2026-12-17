#include <stdio.h>
#include <stdlib.h>
#include "sqlite3.h"
/* usage: eqp db.sqlite "SQL" [text params...]  (params bound as text; a param starting with '#' is bound as int) */
int main(int argc,char**argv){
  sqlite3*db; if(sqlite3_open(argv[1],&db)){fprintf(stderr,"open\n");return 1;}
  char q[65536]; snprintf(q,sizeof q,"EXPLAIN QUERY PLAN %s",argv[2]);
  sqlite3_stmt*st; if(sqlite3_prepare_v2(db,q,-1,&st,0)){fprintf(stderr,"%s\n",sqlite3_errmsg(db));return 1;}
  for(int i=3;i<argc;i++){ if(argv[i][0]=='#') sqlite3_bind_int64(st,i-2,atoll(argv[i]+1)); else sqlite3_bind_text(st,i-2,argv[i],-1,SQLITE_TRANSIENT);}
  printf("[%s] ",sqlite3_libversion());
  while(sqlite3_step(st)==SQLITE_ROW) printf("%s | ",sqlite3_column_text(st,3));
  printf("\n"); return 0;}
