#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include "sqlite3.h"
/* bench db keys_chunks_file "SQL" [pre-sql]: each line of file = JSON array chunk; runs all chunks in BEGIN..ROLLBACK, 3 reps, prints median ms + rows */
static double now(){struct timespec t;clock_gettime(CLOCK_MONOTONIC,&t);return t.tv_sec*1e3+t.tv_nsec/1e6;}
int main(int c,char**v){sqlite3*db;sqlite3_open(v[1],&db);
 if(c>4) sqlite3_exec(db,v[4],0,0,0);
 FILE*f=fopen(v[2],"r");char**L=0;int n=0;size_t cap=0;char*line=0;ssize_t r;
 while((r=getline(&line,&cap,f))>0){L=realloc(L,sizeof(char*)*(n+1));L[n++]=strdup(line);line=0;cap=0;}
 sqlite3_stmt*st;if(sqlite3_prepare_v2(db,v[3],-1,&st,0)){printf("ERR %s\n",sqlite3_errmsg(db));return 1;}
 double t[3];long rows=0;
 for(int rep=0;rep<3;rep++){sqlite3_exec(db,"BEGIN",0,0,0);rows=0;double a=now();
  for(int i=0;i<n;i++){sqlite3_bind_text(st,1,L[i],-1,SQLITE_STATIC);sqlite3_step(st);rows+=sqlite3_changes(db);sqlite3_reset(st);}
  t[rep]=now()-a;sqlite3_exec(db,"ROLLBACK",0,0,0);}
 double m=t[0]>t[1]?(t[1]>t[2]?t[1]:(t[0]>t[2]?t[2]:t[0])):(t[0]>t[2]?t[0]:(t[1]>t[2]?t[2]:t[1]));
 printf("%9.1f ms  rows=%ld  stmts=%d\n",m,rows,n);return 0;}
