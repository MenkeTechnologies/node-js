// Trailing data and reject mode after a complete stream.
const z=require("zlib");const t=(n,f)=>{try{console.log(n,f())}catch(e){console.log(n,e.name,e.code,e.message)}};
const a=z.zstdCompressSync("abc");
const T=(n,b)=>{t(n,()=>z.zstdDecompressSync(b).toString());t(n+"R",()=>z.zstdDecompressSync(b,{rejectGarbageAfterEnd:true}).toString())};
T("junk2",Buffer.concat([a,Buffer.from("xx")]));T("junk12",Buffer.concat([a,Buffer.from("xxxxxxxxxxxx")]));T("trunc2",Buffer.concat([a,a.subarray(0,8)]));T("trunc3",Buffer.concat([a,a.subarray(0,3)]));T("skippable",Buffer.concat([a,Buffer.from([0x50,0x2a,0x4d,0x18,1,0,0,0,9]),a]));
t("infR",()=>z.inflateSync(Buffer.concat([z.deflateSync("abc"),Buffer.from("x")]),{rejectGarbageAfterEnd:true}));
t("brR",()=>z.brotliDecompressSync(Buffer.concat([z.brotliCompressSync("abc"),Buffer.from("x")]),{rejectGarbageAfterEnd:true}));
