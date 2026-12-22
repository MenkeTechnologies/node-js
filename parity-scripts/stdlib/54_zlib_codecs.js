// Errors, dictionaries, trailing data and parameters of every zlib codec.
const z=require("zlib");const t=(n,f)=>{try{console.log(n,f())}catch(e){console.log(n,e.name,e.code,e.errno,e.message)}};
const two=Buffer.concat([z.zstdCompressSync("abc"),z.zstdCompressSync("def")]);
t("zz",()=>z.zstdDecompressSync(two).toString());t("zzr",()=>z.zstdDecompressSync(two,{rejectGarbageAfterEnd:true}).toString());
t("zg",()=>z.zstdDecompressSync(Buffer.concat([z.zstdCompressSync("abc"),Buffer.from("xx")])).toString());
t("zgl",()=>z.zstdDecompressSync(Buffer.concat([z.zstdCompressSync("abc"),Buffer.from("xxxxxxxxxxx")])).toString());
t("bg",()=>z.brotliDecompressSync(Buffer.concat([z.brotliCompressSync("abc"),Buffer.from("xx")])).toString());
t("ze",()=>z.zstdDecompressSync(Buffer.alloc(0)));t("be",()=>z.brotliDecompressSync(Buffer.alloc(0)));
t("gz0",()=>z.gunzipSync(Buffer.concat([z.gzipSync("abc"),Buffer.from([0,0,5])])).toString());
t("gz2",()=>z.gunzipSync(Buffer.concat([z.gzipSync("abc"),z.gzipSync("def")])).toString());
t("zdict",()=>{const d=Buffer.from("hello world this is a dictionary");const c=z.zstdCompressSync("hello world this is a dictionary!!",{dictionary:d});return [c.toString("hex"),z.zstdDecompressSync(c,{dictionary:d}).toString()]});
t("zparam",()=>z.zstdCompressSync("abc",{params:{101:99}}));t("zparam2",()=>z.zstdCompressSync("abc",{params:{[z.constants.ZSTD_c_checksumFlag]:true,100:19}}).toString("hex"));
t("bparam",()=>z.brotliCompressSync("abc",{params:{0:9}}));
t("strat",()=>z.deflateSync("aaaaaaaaabbbbbb",{strategy:2,memLevel:3,windowBits:10}).toString("hex"));
t("gz",()=>z.gzipSync("hello").toString("hex"));t("lv",()=>z.gzipSync("hello",{level:9}).toString("hex"));
t("crc",()=>[z.crc32("abc"),z.crc32("c",z.crc32("ab")),z.crc32c("abc"),z.crc32(Buffer.from("x"),5)]);
