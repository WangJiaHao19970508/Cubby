// 仅实现 GPUI 0.2.2 build.rs 使用的 /T /E /Fh /Vn /O3 契约。
#define COBJMACROS
#include <windows.h>
#include <d3dcompiler.h>
#include <stdio.h>
#include <stdlib.h>
#include <wchar.h>
static char *utf8(const wchar_t *s) { int n=WideCharToMultiByte(CP_UTF8,0,s,-1,NULL,0,NULL,NULL); char *p=malloc(n); if(p) WideCharToMultiByte(CP_UTF8,0,s,-1,p,n,NULL,NULL); return p; }
int wmain(int argc,wchar_t **argv) {
 const wchar_t *target=NULL,*entry=NULL,*out=NULL,*name=NULL,*source=NULL;
 for(int i=1;i<argc;i++){
  if(!wcscmp(argv[i],L"/O3")) continue;
  if(!wcscmp(argv[i],L"/T") && i+1<argc) target=argv[++i];
  else if(!wcscmp(argv[i],L"/E") && i+1<argc) entry=argv[++i];
  else if(!wcscmp(argv[i],L"/Fh") && i+1<argc) out=argv[++i];
  else if(!wcscmp(argv[i],L"/Vn") && i+1<argc) name=argv[++i];
  else if(argv[i][0]!=L'/' && !source) source=argv[i];
  else {fwprintf(stderr,L"不支持的参数：%ls\n",argv[i]);return 2;}
 }
 if(!target||!entry||!out||!name||!source){fputs("缺少着色器编译参数\n",stderr);return 2;}
 char *t=utf8(target),*e=utf8(entry),*n=utf8(name); if(!t||!e||!n)return 3;
 ID3DBlob *code=NULL,*errors=NULL;
 HRESULT hr=D3DCompileFromFile(source,NULL,D3D_COMPILE_STANDARD_FILE_INCLUDE,e,t,D3DCOMPILE_OPTIMIZATION_LEVEL3,0,&code,&errors);
 if(errors){fwrite(ID3D10Blob_GetBufferPointer(errors),1,ID3D10Blob_GetBufferSize(errors),stderr);ID3D10Blob_Release(errors);}
 free(t);free(e);if(FAILED(hr)){fprintf(stderr,"D3DCompileFromFile HRESULT=0x%08lx\n",(unsigned long)hr);free(n);return 1;}
 FILE *f=_wfopen(out,L"wb");if(!f){perror("写入头文件失败");ID3D10Blob_Release(code);free(n);return 1;}
 fprintf(f,"const BYTE %s[] = {\n",n);const unsigned char *bytes=ID3D10Blob_GetBufferPointer(code);SIZE_T len=ID3D10Blob_GetBufferSize(code);
 for(SIZE_T i=0;i<len;i++)fprintf(f,"%u,%s",bytes[i],(i%24==23)?"\n":"");
 fputs("\n};\n",f);int failed=ferror(f);if(fclose(f))failed=1;ID3D10Blob_Release(code);free(n);return failed?1:0;
}
