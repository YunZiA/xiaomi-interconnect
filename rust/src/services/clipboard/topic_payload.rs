//! Xiaomi `universalClipboard` MessageCenter payload.
//!
//! The Android API transports `baseData` and `extendData` as two independent
//! byte arrays.  There is no verified `[base_len][base][extend]` envelope in
//! Xiaomi's MessageCenter protocol, so this module deliberately models the two
//! arrays separately.
//!
//! Reverse-engineered from `UniversalClipData` and `MimeUtils` in
//! `com.milink.service`:
//!
//! * `baseData[0] = (sequence_id << 1) | need_advanced_channel`
//! * `baseData[1..]` contains at most seven one-byte MIME table indexes
//! * a single text/HTML item stores UTF-8 directly in `extendData`
//! * multiple textual items use `[index:u32 LE][len:u32 LE][bytes]...`
//! * the publisher caps the multi-item `extendData` at 2048 bytes
//! * text/HTML larger than 16000 UTF-8 bytes omits inline `extendData` and
//!   requests the advanced channel (`MAX_MESSAGE_CENTER_DATA_LEN` is 16383)

use anyhow::{bail, Context};
use std::collections::HashSet;

pub const MAX_BASE_ITEMS: usize = 7;
pub const MAX_MULTI_EXTEND_BYTES: usize = 2048;
pub const INLINE_TEXT_LIMIT_BYTES: usize = 16_000;
pub const ADVANCED_TEXT_THRESHOLD_BYTES: usize = 20_480;
pub const MAX_SEQUENCE_ID: u8 = 127;

/// Complete 243-entry MIME table (`0x00..=0xF2`) in exact insertion order of
/// `MimeUtils.mMimeMap` (`LinkedHashMap`) from `com.milink.service`.
pub const MIME_TABLE: [&str; 243] = [
    "application/octet-stream", // 0x00 OctetStream
    "application/andrew-inset", // 0x01 AndrewInset
    "application/dsptype", // 0x02 Dsptype
    "application/futuresplash", // 0x03 Futuresplash
    "application/hta", // 0x04 Hta
    "application/mac-binhex40", // 0x05 MacBinhex40
    "application/mac-compactpro", // 0x06 MacCompactpro
    "application/mathematica", // 0x07 Mathematica
    "application/msaccess", // 0x08 Msaccess
    "application/oda", // 0x09 Oda
    "application/ogg", // 0x0A Ogg
    "application/pdf", // 0x0B Pdf
    "application/pgp-keys", // 0x0C PgpKeys
    "application/pgp-signature", // 0x0D PgpSignature
    "application/pics-rules", // 0x0E PicsRules
    "application/rar", // 0x0F Rar
    "application/rdf+xml", // 0x10 RdfXml
    "application/rss+xml", // 0x11 RssXml
    "application/zip", // 0x12 Zip
    "application/vnd.android.package-archive", // 0x13 Apk
    "application/vnd.cinderella", // 0x14 VndCinderella
    "application/vnd.ms-pki.stl", // 0x15 VndMsPkiStl
    "application/vnd.oasis.opendocument.database", // 0x16 VndOasisOpendocumentDatabase
    "application/vnd.oasis.opendocument.formula", // 0x17 VndOasisOpendocumentFormula
    "application/vnd.oasis.opendocument.graphics", // 0x18 VndOasisOpendocumentGraphics
    "application/vnd.oasis.opendocument.graphics-template", // 0x19 VndOasisOpendocumentGraphicsTemplate
    "application/vnd.oasis.opendocument.image", // 0x1A VndOasisOpendocumentImage
    "application/vnd.oasis.opendocument.spreadsheet", // 0x1B VndOasisOpendocumentSpreadsheet
    "application/vnd.oasis.opendocument.spreadsheet-template", // 0x1C VndOasisOpendocumentSpreadsheetTemplate
    "application/vnd.oasis.opendocument.text", // 0x1D VndOasisOpendocumentText
    "application/vnd.oasis.opendocument.text-master", // 0x1E VndOasisOpendocumentTextMaster
    "application/vnd.oasis.opendocument.text-template", // 0x1F VndOasisOpendocumentTextTemplate
    "application/vnd.oasis.opendocument.text-web", // 0x20 VndOasisOpendocumentTextWeb
    "application/vnd.google-earth.kml+xml", // 0x21 VndGoogleEarthKmlXml
    "application/vnd.google-earth.kmz", // 0x22 VndGoogleEarthKmz
    "application/msword", // 0x23 MsWord
    "application/vnd.openxmlformats-officedocument.wordprocessingml.document", // 0x24 Docx
    "application/vnd.openxmlformats-officedocument.wordprocessingml.template", // 0x25 Dotx
    "application/vnd.ms-excel", // 0x26 MsExcel
    "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet", // 0x27 Xlsx
    "application/vnd.openxmlformats-officedocument.spreadsheetml.template", // 0x28 Xltx
    "application/vnd.ms-powerpoint", // 0x29 MsPowerPoint
    "application/vnd.openxmlformats-officedocument.presentationml.presentation", // 0x2A Pptx
    "application/vnd.openxmlformats-officedocument.presentationml.template", // 0x2B Potx
    "application/vnd.openxmlformats-officedocument.presentationml.slideshow", // 0x2C Ppsx
    "application/vnd.rim.cod", // 0x2D VndRimCod
    "application/vnd.smaf", // 0x2E VndSmaf
    "application/vnd.stardivision.calc", // 0x2F VndStardivisionCalc
    "application/vnd.stardivision.draw", // 0x30 VndStardivisionDraw
    "application/vnd.stardivision.impress", // 0x31 VndStardivisionImpress
    "application/vnd.stardivision.math", // 0x32 VndStardivisionMath
    "application/vnd.stardivision.writer", // 0x33 VndStardivisionWriter
    "application/vnd.stardivision.writer-global", // 0x34 VndStardivisionWriterGlobal
    "application/vnd.sun.xml.calc", // 0x35 VndSunXmlCalc
    "application/vnd.sun.xml.calc.template", // 0x36 VndSunXmlCalcTemplate
    "application/vnd.sun.xml.draw", // 0x37 VndSunXmlDraw
    "application/vnd.sun.xml.draw.template", // 0x38 VndSunXmlDrawTemplate
    "application/vnd.sun.xml.impress", // 0x39 VndSunXmlImpress
    "application/vnd.sun.xml.impress.template", // 0x3A VndSunXmlImpressTemplate
    "application/vnd.sun.xml.math", // 0x3B VndSunXmlMath
    "application/vnd.sun.xml.writer", // 0x3C VndSunXmlWriter
    "application/vnd.sun.xml.writer.global", // 0x3D VndSunXmlWriterGlobal
    "application/vnd.sun.xml.writer.template", // 0x3E VndSunXmlWriterTemplate
    "application/vnd.visio", // 0x3F VndVisio
    "application/x-abiword", // 0x40 XAbiword
    "application/x-apple-diskimage", // 0x41 XAppleDiskimage
    "application/x-bcpio", // 0x42 XBcpio
    "application/x-bittorrent", // 0x43 XBittorrent
    "application/x-cdf", // 0x44 XCdf
    "application/x-cdlink", // 0x45 XCdlink
    "application/x-chess-pgn", // 0x46 XChessPgn
    "application/x-cpio", // 0x47 XCpio
    "application/x-debian-package", // 0x48 XDebianPackage
    "application/x-director", // 0x49 XDirector
    "application/x-dms", // 0x4A XDms
    "application/x-doom", // 0x4B XDoom
    "application/x-dvi", // 0x4C XDvi
    "application/x-flac", // 0x4D Flac
    "application/x-font", // 0x4E XFont
    "application/x-freemind", // 0x4F XFreemind
    "application/x-futuresplash", // 0x50 XFuturesplash
    "application/x-gnumeric", // 0x51 XGnumeric
    "application/x-go-sgf", // 0x52 XGoSgf
    "application/x-graphing-calculator", // 0x53 XGraphingCalculator
    "application/x-gtar", // 0x54 Gtar
    "application/x-hdf", // 0x55 XHdf
    "application/x-ica", // 0x56 XIca
    "application/x-internet-signup", // 0x57 XInternetSignup
    "application/x-iphone", // 0x58 XIphone
    "application/x-iso9660-image", // 0x59 Iso
    "application/x-jmol", // 0x5A XJmol
    "application/x-kchart", // 0x5B XKchart
    "application/x-killustrator", // 0x5C XKillustrator
    "application/x-koan", // 0x5D XKoan
    "application/x-kpresenter", // 0x5E XKpresenter
    "application/x-kspread", // 0x5F XKspread
    "application/x-kword", // 0x60 XKword
    "application/x-latex", // 0x61 XLatex
    "application/x-lha", // 0x62 XLha
    "application/x-lzh", // 0x63 XLzh
    "application/x-lzx", // 0x64 XLzx
    "application/x-maker", // 0x65 XMaker
    "application/x-mif", // 0x66 XMif
    "application/x-ms-wmd", // 0x67 XMsWmd
    "application/x-ms-wmz", // 0x68 XMsWmz
    "application/x-msi", // 0x69 XMsi
    "application/x-ns-proxy-autoconfig", // 0x6A XNsProxyAutoconfig
    "application/x-nwc", // 0x6B XNwc
    "application/x-object", // 0x6C XObject
    "application/x-oz-application", // 0x6D XOzApplication
    "application/x-pkcs12", // 0x6E XPkcs12
    "application/x-pkcs7-certreqresp", // 0x6F XPkcs7Certreqresp
    "application/x-pkcs7-crl", // 0x70 XPkcs7Crl
    "application/x-quicktimeplayer", // 0x71 XQuicktimeplayer
    "application/x-shar", // 0x72 XShar
    "application/x-shockwave-flash", // 0x73 XShockwaveFlash
    "application/x-stuffit", // 0x74 XStuffit
    "application/x-sv4cpio", // 0x75 XSv4cpio
    "application/x-sv4crc", // 0x76 XSv4crc
    "application/x-tar", // 0x77 Tar
    "application/x-texinfo", // 0x78 XTexinfo
    "application/x-troff", // 0x79 XTroff
    "application/x-troff-man", // 0x7A XTroffMan
    "application/x-ustar", // 0x7B XUstar
    "application/x-wais-source", // 0x7C XWaisSource
    "application/x-wingz", // 0x7D XWingz
    "application/x-webarchive", // 0x7E XWebarchive
    "application/x-webarchive-xml", // 0x7F XWebarchiveXml
    "application/x-x509-ca-cert", // 0x80 XX509CaCert
    "application/x-x509-user-cert", // 0x81 XX509UserCert
    "application/x-xcf", // 0x82 XXcf
    "application/x-xfig", // 0x83 XXfig
    "application/xhtml+xml", // 0x84 XhtmlXml
    "audio/3gpp", // 0x85 ThreeGppAudio
    "audio/amr", // 0x86 Amr
    "audio/basic", // 0x87 AudioBasic
    "audio/midi", // 0x88 AudioMidi
    "audio/mobile-xmf", // 0x89 AudioMobileXmf
    "audio/mpeg", // 0x8A Mp3
    "audio/mpegurl", // 0x8B M3u
    "audio/prs.sid", // 0x8C AudioPrsSid
    "audio/x-aiff", // 0x8D AudioXAiff
    "audio/x-gsm", // 0x8E AudioXGsm
    "audio/x-mpegurl", // 0x8F AudioXMpegurl
    "audio/x-ms-wma", // 0x90 Wma
    "audio/x-ms-wax", // 0x91 AudioXMsWax
    "audio/x-pn-realaudio", // 0x92 AudioXPnRealaudio
    "audio/x-realaudio", // 0x93 AudioXRealaudio
    "audio/x-scpls", // 0x94 AudioXScpls
    "audio/x-sd2", // 0x95 AudioXSd2
    "audio/x-wav", // 0x96 Wav
    "image/bmp", // 0x97 Bmp
    "image/gif", // 0x98 Gif
    "image/ico", // 0x99 Ico
    "image/ief", // 0x9A Ief
    "image/jpeg", // 0x9B Jpeg
    "image/pcx", // 0x9C Pcx
    "image/png", // 0x9D Png
    "image/svg+xml", // 0x9E Svg
    "image/tiff", // 0x9F Tiff
    "image/vnd.djvu", // 0xA0 ImageVndDjvu
    "image/vnd.wap.wbmp", // 0xA1 ImageVndWapWbmp
    "image/x-cmu-raster", // 0xA2 ImageXCmuRaster
    "image/x-coreldraw", // 0xA3 ImageXCoreldraw
    "image/x-coreldrawpattern", // 0xA4 ImageXCoreldrawpattern
    "image/x-coreldrawtemplate", // 0xA5 ImageXCoreldrawtemplate
    "image/x-corelphotopaint", // 0xA6 ImageXCorelphotopaint
    "image/x-icon", // 0xA7 ImageXIcon
    "image/x-jg", // 0xA8 ImageXJg
    "image/x-jng", // 0xA9 ImageXJng
    "image/x-ms-bmp", // 0xAA ImageXMsBmp
    "image/x-photoshop", // 0xAB Psd
    "image/x-portable-anymap", // 0xAC ImageXPortableAnymap
    "image/x-portable-bitmap", // 0xAD ImageXPortableBitmap
    "image/x-portable-graymap", // 0xAE ImageXPortableGraymap
    "image/x-portable-pixmap", // 0xAF ImageXPortablePixmap
    "image/x-rgb", // 0xB0 ImageXRgb
    "image/x-xbitmap", // 0xB1 ImageXXbitmap
    "image/x-xpixmap", // 0xB2 ImageXXpixmap
    "image/x-xwindowdump", // 0xB3 ImageXXwindowdump
    "model/iges", // 0xB4 ModelIges
    "model/mesh", // 0xB5 ModelMesh
    "text/calendar", // 0xB6 Calendar
    "text/comma-separated-values", // 0xB7 Csv
    "text/css", // 0xB8 Css
    "text/html", // 0xB9 HtmlFile
    "text/h323", // 0xBA TextH323
    "text/iuls", // 0xBB TextIuls
    "text/mathml", // 0xBC TextMathml
    "text/plain", // 0xBD PlainTextFile
    "text/richtext", // 0xBE TextRichtext
    "text/rtf", // 0xBF Rtf
    "text/texmacs", // 0xC0 TextTexmacs
    "text/text", // 0xC1 TextText
    "text/tab-separated-values", // 0xC2 Tsv
    "text/xml", // 0xC3 Xml
    "text/x-bibtex", // 0xC4 TextXBibtex
    "text/x-boo", // 0xC5 TextXBoo
    "text/x-c++hdr", // 0xC6 TextXCHdr
    "text/x-c++src", // 0xC7 TextXCSrc
    "text/x-chdr", // 0xC8 TextXChdr
    "text/x-component", // 0xC9 TextXComponent
    "text/x-csh", // 0xCA TextXCsh
    "text/x-csrc", // 0xCB TextXCsrc
    "text/x-dsrc", // 0xCC TextXDsrc
    "text/x-haskell", // 0xCD TextXHaskell
    "text/x-java", // 0xCE TextXJava
    "text/x-literate-haskell", // 0xCF TextXLiterateHaskell
    "text/x-moc", // 0xD0 TextXMoc
    "text/x-pascal", // 0xD1 TextXPascal
    "text/x-pcs-gcd", // 0xD2 TextXPcsGcd
    "text/x-setext", // 0xD3 TextXSetext
    "text/x-tcl", // 0xD4 TextXTcl
    "text/x-tex", // 0xD5 TextXTex
    "text/x-vcalendar", // 0xD6 TextXVcalendar
    "text/x-vcard", // 0xD7 Vcard
    "video/3gpp", // 0xD8 Video3Gpp
    "video/dl", // 0xD9 VideoDl
    "video/dv", // 0xDA VideoDv
    "video/fli", // 0xDB VideoFli
    "video/m4v", // 0xDC VideoM4v
    "video/mpeg", // 0xDD VideoMpeg
    "video/mp4", // 0xDE VideoMp4
    "video/quicktime", // 0xDF VideoQuicktime
    "video/vnd.mpegurl", // 0xE0 VideoVndMpegUrl
    "video/x-la-asf", // 0xE1 VideoXLaAsf
    "video/x-mng", // 0xE2 VideoXMng
    "video/x-ms-asf", // 0xE3 VideoXMsAsf
    "video/x-ms-wm", // 0xE4 VideoXMsWm
    "video/x-ms-wmv", // 0xE5 VideoXMsWmv
    "video/x-ms-wmx", // 0xE6 VideoXMsWmx
    "video/x-ms-wvx", // 0xE7 VideoXMsWvx
    "video/x-msvideo", // 0xE8 VideoXMsVideo
    "video/x-sgi-movie", // 0xE9 VideoXSgiMovie
    "x-conference/x-cooltalk", // 0xEA XConferenceXCooltalk
    "x-epoc/x-sisx-app", // 0xEB XEpocXSisxApp
    "text/universal", // 0xEC Text
    "text/universal-html", // 0xED Html
    "image/universal-bmp", // 0xEE Bitmap
    "text/universal-both-text-html", // 0xEF TextAndHtml
    "image/*", // 0xF0 Image
    "image/heic", // 0xF1 Heic
    "image/heif", // 0xF2 Heif
];

const MIME_DEFAULT_EXTENSIONS: [&str; 243] = [
    "bin", // 0x00 OctetStream
    "ez", // 0x01 AndrewInset
    "tsp", // 0x02 Dsptype
    "spl", // 0x03 Futuresplash
    "hta", // 0x04 Hta
    "hqx", // 0x05 MacBinhex40
    "cpt", // 0x06 MacCompactpro
    "nb", // 0x07 Mathematica
    "mdb", // 0x08 Msaccess
    "oda", // 0x09 Oda
    "ogg", // 0x0A Ogg
    "pdf", // 0x0B Pdf
    "key", // 0x0C PgpKeys
    "pgp", // 0x0D PgpSignature
    "prf", // 0x0E PicsRules
    "rar", // 0x0F Rar
    "rdf", // 0x10 RdfXml
    "rss", // 0x11 RssXml
    "zip", // 0x12 Zip
    "apk", // 0x13 Apk
    "cdy", // 0x14 VndCinderella
    "stl", // 0x15 VndMsPkiStl
    "odb", // 0x16 VndOasisOpendocumentDatabase
    "odf", // 0x17 VndOasisOpendocumentFormula
    "odg", // 0x18 VndOasisOpendocumentGraphics
    "otg", // 0x19 VndOasisOpendocumentGraphicsTemplate
    "odi", // 0x1A VndOasisOpendocumentImage
    "ods", // 0x1B VndOasisOpendocumentSpreadsheet
    "ots", // 0x1C VndOasisOpendocumentSpreadsheetTemplate
    "odt", // 0x1D VndOasisOpendocumentText
    "odm", // 0x1E VndOasisOpendocumentTextMaster
    "ott", // 0x1F VndOasisOpendocumentTextTemplate
    "oth", // 0x20 VndOasisOpendocumentTextWeb
    "kml", // 0x21 VndGoogleEarthKmlXml
    "kmz", // 0x22 VndGoogleEarthKmz
    "doc", // 0x23 MsWord
    "docx", // 0x24 Docx
    "dotx", // 0x25 Dotx
    "xls", // 0x26 MsExcel
    "xlsx", // 0x27 Xlsx
    "xltx", // 0x28 Xltx
    "ppt", // 0x29 MsPowerPoint
    "pptx", // 0x2A Pptx
    "potx", // 0x2B Potx
    "ppsx", // 0x2C Ppsx
    "cod", // 0x2D VndRimCod
    "mmf", // 0x2E VndSmaf
    "sdc", // 0x2F VndStardivisionCalc
    "sda", // 0x30 VndStardivisionDraw
    "sdd", // 0x31 VndStardivisionImpress
    "smf", // 0x32 VndStardivisionMath
    "sdw", // 0x33 VndStardivisionWriter
    "sgl", // 0x34 VndStardivisionWriterGlobal
    "sxc", // 0x35 VndSunXmlCalc
    "stc", // 0x36 VndSunXmlCalcTemplate
    "sxd", // 0x37 VndSunXmlDraw
    "std", // 0x38 VndSunXmlDrawTemplate
    "sxi", // 0x39 VndSunXmlImpress
    "sti", // 0x3A VndSunXmlImpressTemplate
    "sxm", // 0x3B VndSunXmlMath
    "sxw", // 0x3C VndSunXmlWriter
    "sxg", // 0x3D VndSunXmlWriterGlobal
    "stw", // 0x3E VndSunXmlWriterTemplate
    "vsd", // 0x3F VndVisio
    "abw", // 0x40 XAbiword
    "dmg", // 0x41 XAppleDiskimage
    "bcpio", // 0x42 XBcpio
    "torrent", // 0x43 XBittorrent
    "cdf", // 0x44 XCdf
    "vcd", // 0x45 XCdlink
    "pgn", // 0x46 XChessPgn
    "cpio", // 0x47 XCpio
    "deb", // 0x48 XDebianPackage
    "dcr", // 0x49 XDirector
    "dms", // 0x4A XDms
    "wad", // 0x4B XDoom
    "dvi", // 0x4C XDvi
    "flac", // 0x4D Flac
    "pfa", // 0x4E XFont
    "mm", // 0x4F XFreemind
    "spl", // 0x50 XFuturesplash
    "gnumeric", // 0x51 XGnumeric
    "sgf", // 0x52 XGoSgf
    "gcf", // 0x53 XGraphingCalculator
    "gtar", // 0x54 Gtar
    "hdf", // 0x55 XHdf
    "ica", // 0x56 XIca
    "ins", // 0x57 XInternetSignup
    "iii", // 0x58 XIphone
    "iso", // 0x59 Iso
    "jmz", // 0x5A XJmol
    "chrt", // 0x5B XKchart
    "kil", // 0x5C XKillustrator
    "skp", // 0x5D XKoan
    "kpr", // 0x5E XKpresenter
    "ksp", // 0x5F XKspread
    "kwd", // 0x60 XKword
    "latex", // 0x61 XLatex
    "lha", // 0x62 XLha
    "lzh", // 0x63 XLzh
    "lzx", // 0x64 XLzx
    "frm", // 0x65 XMaker
    "mif", // 0x66 XMif
    "wmd", // 0x67 XMsWmd
    "wmz", // 0x68 XMsWmz
    "msi", // 0x69 XMsi
    "pac", // 0x6A XNsProxyAutoconfig
    "nwc", // 0x6B XNwc
    "o", // 0x6C XObject
    "oza", // 0x6D XOzApplication
    "p12", // 0x6E XPkcs12
    "p7r", // 0x6F XPkcs7Certreqresp
    "crl", // 0x70 XPkcs7Crl
    "qtl", // 0x71 XQuicktimeplayer
    "shar", // 0x72 XShar
    "swf", // 0x73 XShockwaveFlash
    "sit", // 0x74 XStuffit
    "sv4cpio", // 0x75 XSv4cpio
    "sv4crc", // 0x76 XSv4crc
    "tar", // 0x77 Tar
    "texinfo", // 0x78 XTexinfo
    "t", // 0x79 XTroff
    "man", // 0x7A XTroffMan
    "ustar", // 0x7B XUstar
    "src", // 0x7C XWaisSource
    "wz", // 0x7D XWingz
    "webarchive", // 0x7E XWebarchive
    "webarchivexml", // 0x7F XWebarchiveXml
    "crt", // 0x80 XX509CaCert
    "crt", // 0x81 XX509UserCert
    "xcf", // 0x82 XXcf
    "fig", // 0x83 XXfig
    "xhtml", // 0x84 XhtmlXml
    "3gpp", // 0x85 ThreeGppAudio
    "amr", // 0x86 Amr
    "snd", // 0x87 AudioBasic
    "mid", // 0x88 AudioMidi
    "mxmf", // 0x89 AudioMobileXmf
    "mp3", // 0x8A Mp3
    "m3u", // 0x8B M3u
    "sid", // 0x8C AudioPrsSid
    "aif", // 0x8D AudioXAiff
    "gsm", // 0x8E AudioXGsm
    "m3u", // 0x8F AudioXMpegurl
    "wma", // 0x90 Wma
    "wax", // 0x91 AudioXMsWax
    "ra", // 0x92 AudioXPnRealaudio
    "ra", // 0x93 AudioXRealaudio
    "pls", // 0x94 AudioXScpls
    "sd2", // 0x95 AudioXSd2
    "wav", // 0x96 Wav
    "bmp", // 0x97 Bmp
    "gif", // 0x98 Gif
    "ico", // 0x99 Ico
    "ief", // 0x9A Ief
    "jpg", // 0x9B Jpeg
    "pcx", // 0x9C Pcx
    "png", // 0x9D Png
    "svg", // 0x9E Svg
    "tiff", // 0x9F Tiff
    "djvu", // 0xA0 ImageVndDjvu
    "wbmp", // 0xA1 ImageVndWapWbmp
    "ras", // 0xA2 ImageXCmuRaster
    "cdr", // 0xA3 ImageXCoreldraw
    "pat", // 0xA4 ImageXCoreldrawpattern
    "cdt", // 0xA5 ImageXCoreldrawtemplate
    "cpt", // 0xA6 ImageXCorelphotopaint
    "ico", // 0xA7 ImageXIcon
    "art", // 0xA8 ImageXJg
    "jng", // 0xA9 ImageXJng
    "bmp", // 0xAA ImageXMsBmp
    "psd", // 0xAB Psd
    "pnm", // 0xAC ImageXPortableAnymap
    "pbm", // 0xAD ImageXPortableBitmap
    "pgm", // 0xAE ImageXPortableGraymap
    "ppm", // 0xAF ImageXPortablePixmap
    "rgb", // 0xB0 ImageXRgb
    "xbm", // 0xB1 ImageXXbitmap
    "xpm", // 0xB2 ImageXXpixmap
    "xwd", // 0xB3 ImageXXwindowdump
    "igs", // 0xB4 ModelIges
    "msh", // 0xB5 ModelMesh
    "ics", // 0xB6 Calendar
    "csv", // 0xB7 Csv
    "css", // 0xB8 Css
    "html", // 0xB9 HtmlFile
    "323", // 0xBA TextH323
    "uls", // 0xBB TextIuls
    "mml", // 0xBC TextMathml
    "txt", // 0xBD PlainTextFile
    "rtx", // 0xBE TextRichtext
    "rtf", // 0xBF Rtf
    "ts", // 0xC0 TextTexmacs
    "phps", // 0xC1 TextText
    "tsv", // 0xC2 Tsv
    "xml", // 0xC3 Xml
    "bib", // 0xC4 TextXBibtex
    "boo", // 0xC5 TextXBoo
    "h++", // 0xC6 TextXCHdr
    "c++", // 0xC7 TextXCSrc
    "h", // 0xC8 TextXChdr
    "htc", // 0xC9 TextXComponent
    "csh", // 0xCA TextXCsh
    "c", // 0xCB TextXCsrc
    "d", // 0xCC TextXDsrc
    "hs", // 0xCD TextXHaskell
    "java", // 0xCE TextXJava
    "lhs", // 0xCF TextXLiterateHaskell
    "moc", // 0xD0 TextXMoc
    "p", // 0xD1 TextXPascal
    "gcd", // 0xD2 TextXPcsGcd
    "etx", // 0xD3 TextXSetext
    "tcl", // 0xD4 TextXTcl
    "tex", // 0xD5 TextXTex
    "vcs", // 0xD6 TextXVcalendar
    "vcf", // 0xD7 Vcard
    "3gpp", // 0xD8 Video3Gpp
    "dl", // 0xD9 VideoDl
    "dif", // 0xDA VideoDv
    "fli", // 0xDB VideoFli
    "m4v", // 0xDC VideoM4v
    "mpeg", // 0xDD VideoMpeg
    "mp4", // 0xDE VideoMp4
    "mov", // 0xDF VideoQuicktime
    "mxu", // 0xE0 VideoVndMpegUrl
    "lsf", // 0xE1 VideoXLaAsf
    "mng", // 0xE2 VideoXMng
    "asf", // 0xE3 VideoXMsAsf
    "wm", // 0xE4 VideoXMsWm
    "wmv", // 0xE5 VideoXMsWmv
    "wmx", // 0xE6 VideoXMsWmx
    "wvx", // 0xE7 VideoXMsWvx
    "avi", // 0xE8 VideoXMsVideo
    "movie", // 0xE9 VideoXSgiMovie
    "ice", // 0xEA XConferenceXCooltalk
    "sisx", // 0xEB XEpocXSisxApp
    "txt", // 0xEC Text
    "html", // 0xED Html
    "bmp", // 0xEE Bitmap
    "html", // 0xEF TextAndHtml
    "img", // 0xF0 Image
    "heic", // 0xF1 Heic
    "heif", // 0xF2 Heif
];

/// Index in Xiaomi's insertion-ordered `MimeUtils.mMimeMap` (`0x00..=0xF2`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum MimeCode {
    OctetStream = 0x00,
    AndrewInset = 0x01,
    Dsptype = 0x02,
    Futuresplash = 0x03,
    Hta = 0x04,
    MacBinhex40 = 0x05,
    MacCompactpro = 0x06,
    Mathematica = 0x07,
    Msaccess = 0x08,
    Oda = 0x09,
    Ogg = 0x0A,
    Pdf = 0x0B,
    PgpKeys = 0x0C,
    PgpSignature = 0x0D,
    PicsRules = 0x0E,
    Rar = 0x0F,
    RdfXml = 0x10,
    RssXml = 0x11,
    Zip = 0x12,
    Apk = 0x13,
    VndCinderella = 0x14,
    VndMsPkiStl = 0x15,
    VndOasisOpendocumentDatabase = 0x16,
    VndOasisOpendocumentFormula = 0x17,
    VndOasisOpendocumentGraphics = 0x18,
    VndOasisOpendocumentGraphicsTemplate = 0x19,
    VndOasisOpendocumentImage = 0x1A,
    VndOasisOpendocumentSpreadsheet = 0x1B,
    VndOasisOpendocumentSpreadsheetTemplate = 0x1C,
    VndOasisOpendocumentText = 0x1D,
    VndOasisOpendocumentTextMaster = 0x1E,
    VndOasisOpendocumentTextTemplate = 0x1F,
    VndOasisOpendocumentTextWeb = 0x20,
    VndGoogleEarthKmlXml = 0x21,
    VndGoogleEarthKmz = 0x22,
    MsWord = 0x23,
    Docx = 0x24,
    Dotx = 0x25,
    MsExcel = 0x26,
    Xlsx = 0x27,
    Xltx = 0x28,
    MsPowerPoint = 0x29,
    Pptx = 0x2A,
    Potx = 0x2B,
    Ppsx = 0x2C,
    VndRimCod = 0x2D,
    VndSmaf = 0x2E,
    VndStardivisionCalc = 0x2F,
    VndStardivisionDraw = 0x30,
    VndStardivisionImpress = 0x31,
    VndStardivisionMath = 0x32,
    VndStardivisionWriter = 0x33,
    VndStardivisionWriterGlobal = 0x34,
    VndSunXmlCalc = 0x35,
    VndSunXmlCalcTemplate = 0x36,
    VndSunXmlDraw = 0x37,
    VndSunXmlDrawTemplate = 0x38,
    VndSunXmlImpress = 0x39,
    VndSunXmlImpressTemplate = 0x3A,
    VndSunXmlMath = 0x3B,
    VndSunXmlWriter = 0x3C,
    VndSunXmlWriterGlobal = 0x3D,
    VndSunXmlWriterTemplate = 0x3E,
    VndVisio = 0x3F,
    XAbiword = 0x40,
    XAppleDiskimage = 0x41,
    XBcpio = 0x42,
    XBittorrent = 0x43,
    XCdf = 0x44,
    XCdlink = 0x45,
    XChessPgn = 0x46,
    XCpio = 0x47,
    XDebianPackage = 0x48,
    XDirector = 0x49,
    XDms = 0x4A,
    XDoom = 0x4B,
    XDvi = 0x4C,
    Flac = 0x4D,
    XFont = 0x4E,
    XFreemind = 0x4F,
    XFuturesplash = 0x50,
    XGnumeric = 0x51,
    XGoSgf = 0x52,
    XGraphingCalculator = 0x53,
    Gtar = 0x54,
    XHdf = 0x55,
    XIca = 0x56,
    XInternetSignup = 0x57,
    XIphone = 0x58,
    Iso = 0x59,
    XJmol = 0x5A,
    XKchart = 0x5B,
    XKillustrator = 0x5C,
    XKoan = 0x5D,
    XKpresenter = 0x5E,
    XKspread = 0x5F,
    XKword = 0x60,
    XLatex = 0x61,
    XLha = 0x62,
    XLzh = 0x63,
    XLzx = 0x64,
    XMaker = 0x65,
    XMif = 0x66,
    XMsWmd = 0x67,
    XMsWmz = 0x68,
    XMsi = 0x69,
    XNsProxyAutoconfig = 0x6A,
    XNwc = 0x6B,
    XObject = 0x6C,
    XOzApplication = 0x6D,
    XPkcs12 = 0x6E,
    XPkcs7Certreqresp = 0x6F,
    XPkcs7Crl = 0x70,
    XQuicktimeplayer = 0x71,
    XShar = 0x72,
    XShockwaveFlash = 0x73,
    XStuffit = 0x74,
    XSv4cpio = 0x75,
    XSv4crc = 0x76,
    Tar = 0x77,
    XTexinfo = 0x78,
    XTroff = 0x79,
    XTroffMan = 0x7A,
    XUstar = 0x7B,
    XWaisSource = 0x7C,
    XWingz = 0x7D,
    XWebarchive = 0x7E,
    XWebarchiveXml = 0x7F,
    XX509CaCert = 0x80,
    XX509UserCert = 0x81,
    XXcf = 0x82,
    XXfig = 0x83,
    XhtmlXml = 0x84,
    ThreeGppAudio = 0x85,
    Amr = 0x86,
    AudioBasic = 0x87,
    AudioMidi = 0x88,
    AudioMobileXmf = 0x89,
    Mp3 = 0x8A,
    M3u = 0x8B,
    AudioPrsSid = 0x8C,
    AudioXAiff = 0x8D,
    AudioXGsm = 0x8E,
    AudioXMpegurl = 0x8F,
    Wma = 0x90,
    AudioXMsWax = 0x91,
    AudioXPnRealaudio = 0x92,
    AudioXRealaudio = 0x93,
    AudioXScpls = 0x94,
    AudioXSd2 = 0x95,
    Wav = 0x96,
    Bmp = 0x97,
    Gif = 0x98,
    Ico = 0x99,
    Ief = 0x9A,
    Jpeg = 0x9B,
    Pcx = 0x9C,
    Png = 0x9D,
    Svg = 0x9E,
    Tiff = 0x9F,
    ImageVndDjvu = 0xA0,
    ImageVndWapWbmp = 0xA1,
    ImageXCmuRaster = 0xA2,
    ImageXCoreldraw = 0xA3,
    ImageXCoreldrawpattern = 0xA4,
    ImageXCoreldrawtemplate = 0xA5,
    ImageXCorelphotopaint = 0xA6,
    ImageXIcon = 0xA7,
    ImageXJg = 0xA8,
    ImageXJng = 0xA9,
    ImageXMsBmp = 0xAA,
    Psd = 0xAB,
    ImageXPortableAnymap = 0xAC,
    ImageXPortableBitmap = 0xAD,
    ImageXPortableGraymap = 0xAE,
    ImageXPortablePixmap = 0xAF,
    ImageXRgb = 0xB0,
    ImageXXbitmap = 0xB1,
    ImageXXpixmap = 0xB2,
    ImageXXwindowdump = 0xB3,
    ModelIges = 0xB4,
    ModelMesh = 0xB5,
    Calendar = 0xB6,
    Csv = 0xB7,
    Css = 0xB8,
    HtmlFile = 0xB9,
    TextH323 = 0xBA,
    TextIuls = 0xBB,
    TextMathml = 0xBC,
    PlainTextFile = 0xBD,
    TextRichtext = 0xBE,
    Rtf = 0xBF,
    TextTexmacs = 0xC0,
    TextText = 0xC1,
    Tsv = 0xC2,
    Xml = 0xC3,
    TextXBibtex = 0xC4,
    TextXBoo = 0xC5,
    TextXCHdr = 0xC6,
    TextXCSrc = 0xC7,
    TextXChdr = 0xC8,
    TextXComponent = 0xC9,
    TextXCsh = 0xCA,
    TextXCsrc = 0xCB,
    TextXDsrc = 0xCC,
    TextXHaskell = 0xCD,
    TextXJava = 0xCE,
    TextXLiterateHaskell = 0xCF,
    TextXMoc = 0xD0,
    TextXPascal = 0xD1,
    TextXPcsGcd = 0xD2,
    TextXSetext = 0xD3,
    TextXTcl = 0xD4,
    TextXTex = 0xD5,
    TextXVcalendar = 0xD6,
    Vcard = 0xD7,
    Video3Gpp = 0xD8,
    VideoDl = 0xD9,
    VideoDv = 0xDA,
    VideoFli = 0xDB,
    VideoM4v = 0xDC,
    VideoMpeg = 0xDD,
    VideoMp4 = 0xDE,
    VideoQuicktime = 0xDF,
    VideoVndMpegUrl = 0xE0,
    VideoXLaAsf = 0xE1,
    VideoXMng = 0xE2,
    VideoXMsAsf = 0xE3,
    VideoXMsWm = 0xE4,
    VideoXMsWmv = 0xE5,
    VideoXMsWmx = 0xE6,
    VideoXMsWvx = 0xE7,
    VideoXMsVideo = 0xE8,
    VideoXSgiMovie = 0xE9,
    XConferenceXCooltalk = 0xEA,
    XEpocXSisxApp = 0xEB,
    Text = 0xEC,
    Html = 0xED,
    Bitmap = 0xEE,
    TextAndHtml = 0xEF,
    Image = 0xF0,
    Heic = 0xF1,
    Heif = 0xF2,
}

#[allow(non_upper_case_globals)]
impl MimeCode {
    pub const ThreeGppVideo: Self = Self::Video3Gpp;
    pub const Mp4: Self = Self::VideoMp4;
    pub const Mpeg: Self = Self::VideoMpeg;
    pub const Quicktime: Self = Self::VideoQuicktime;
    pub const Asf: Self = Self::VideoXMsAsf;
    pub const Wmv: Self = Self::VideoXMsWmv;
    pub const Avi: Self = Self::VideoXMsVideo;
    pub const Movie: Self = Self::VideoXSgiMovie;
    pub const ImageWildcard: Self = Self::Image;

    pub fn from_mime_str(value: &str) -> Option<Self> {
        let normalized = value.split(';').next().unwrap_or(value).trim();
        if normalized.is_empty() {
            return None;
        }
        if let Some(index) = MIME_TABLE
            .iter()
            .position(|entry| entry.eq_ignore_ascii_case(normalized))
        {
            return Self::try_from(index as u8).ok();
        }
        match normalized.to_ascii_lowercase().as_str() {
            "image/jpg" | "image/pjpeg" => Some(Self::Jpeg),
            "audio/mp3" | "audio/x-mp3" | "audio/mp4" | "audio/m4a" | "audio/x-m4a" => {
                Some(Self::Mp3)
            }
            "audio/wav" | "audio/wave" | "audio/vnd.wave" => Some(Self::Wav),
            "application/x-rar-compressed" | "application/vnd.rar" | "application/x-rar" => {
                Some(Self::Rar)
            }
            "text/csv" | "application/csv" => Some(Self::Csv),
            "application/xml" => Some(Self::Xml),
            "video/x-msvideo" | "video/avi" | "video/msvideo" => Some(Self::VideoXMsVideo),
            "image/vnd.microsoft.icon" => Some(Self::Ico),
            "audio/ogg" | "video/ogg" => Some(Self::Ogg),
            "audio/flac" => Some(Self::Flac),
            "application/rtf" | "application/x-rtf" => Some(Self::Rtf),
            "application/x-zip-compressed" | "application/x-zip" => Some(Self::Zip),
            "application/tar" => Some(Self::Tar),
            "application/gzip" | "application/x-gzip" | "application/x-tgz" => Some(Self::Gtar),
            _ => None,
        }
    }

    pub fn from_file_mime_or_default(value: &str) -> Self {
        match Self::from_mime_str(value) {
            Some(Self::Text | Self::Html | Self::Bitmap | Self::TextAndHtml) | None => {
                Self::OctetStream
            }
            Some(code) => code,
        }
    }

    pub const fn as_mime_str(&self) -> &'static str {
        MIME_TABLE[*self as usize]
    }

    pub const fn to_mime_str(self) -> &'static str {
        MIME_TABLE[self as usize]
    }

    pub const fn default_extension(self) -> &'static str {
        MIME_DEFAULT_EXTENSIONS[self as usize]
    }

    pub const fn as_u8(self) -> u8 {
        self as u8
    }
}

impl TryFrom<u8> for MimeCode {
    type Error = anyhow::Error;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            0x00 => Ok(Self::OctetStream),
            0x01 => Ok(Self::AndrewInset),
            0x02 => Ok(Self::Dsptype),
            0x03 => Ok(Self::Futuresplash),
            0x04 => Ok(Self::Hta),
            0x05 => Ok(Self::MacBinhex40),
            0x06 => Ok(Self::MacCompactpro),
            0x07 => Ok(Self::Mathematica),
            0x08 => Ok(Self::Msaccess),
            0x09 => Ok(Self::Oda),
            0x0A => Ok(Self::Ogg),
            0x0B => Ok(Self::Pdf),
            0x0C => Ok(Self::PgpKeys),
            0x0D => Ok(Self::PgpSignature),
            0x0E => Ok(Self::PicsRules),
            0x0F => Ok(Self::Rar),
            0x10 => Ok(Self::RdfXml),
            0x11 => Ok(Self::RssXml),
            0x12 => Ok(Self::Zip),
            0x13 => Ok(Self::Apk),
            0x14 => Ok(Self::VndCinderella),
            0x15 => Ok(Self::VndMsPkiStl),
            0x16 => Ok(Self::VndOasisOpendocumentDatabase),
            0x17 => Ok(Self::VndOasisOpendocumentFormula),
            0x18 => Ok(Self::VndOasisOpendocumentGraphics),
            0x19 => Ok(Self::VndOasisOpendocumentGraphicsTemplate),
            0x1A => Ok(Self::VndOasisOpendocumentImage),
            0x1B => Ok(Self::VndOasisOpendocumentSpreadsheet),
            0x1C => Ok(Self::VndOasisOpendocumentSpreadsheetTemplate),
            0x1D => Ok(Self::VndOasisOpendocumentText),
            0x1E => Ok(Self::VndOasisOpendocumentTextMaster),
            0x1F => Ok(Self::VndOasisOpendocumentTextTemplate),
            0x20 => Ok(Self::VndOasisOpendocumentTextWeb),
            0x21 => Ok(Self::VndGoogleEarthKmlXml),
            0x22 => Ok(Self::VndGoogleEarthKmz),
            0x23 => Ok(Self::MsWord),
            0x24 => Ok(Self::Docx),
            0x25 => Ok(Self::Dotx),
            0x26 => Ok(Self::MsExcel),
            0x27 => Ok(Self::Xlsx),
            0x28 => Ok(Self::Xltx),
            0x29 => Ok(Self::MsPowerPoint),
            0x2A => Ok(Self::Pptx),
            0x2B => Ok(Self::Potx),
            0x2C => Ok(Self::Ppsx),
            0x2D => Ok(Self::VndRimCod),
            0x2E => Ok(Self::VndSmaf),
            0x2F => Ok(Self::VndStardivisionCalc),
            0x30 => Ok(Self::VndStardivisionDraw),
            0x31 => Ok(Self::VndStardivisionImpress),
            0x32 => Ok(Self::VndStardivisionMath),
            0x33 => Ok(Self::VndStardivisionWriter),
            0x34 => Ok(Self::VndStardivisionWriterGlobal),
            0x35 => Ok(Self::VndSunXmlCalc),
            0x36 => Ok(Self::VndSunXmlCalcTemplate),
            0x37 => Ok(Self::VndSunXmlDraw),
            0x38 => Ok(Self::VndSunXmlDrawTemplate),
            0x39 => Ok(Self::VndSunXmlImpress),
            0x3A => Ok(Self::VndSunXmlImpressTemplate),
            0x3B => Ok(Self::VndSunXmlMath),
            0x3C => Ok(Self::VndSunXmlWriter),
            0x3D => Ok(Self::VndSunXmlWriterGlobal),
            0x3E => Ok(Self::VndSunXmlWriterTemplate),
            0x3F => Ok(Self::VndVisio),
            0x40 => Ok(Self::XAbiword),
            0x41 => Ok(Self::XAppleDiskimage),
            0x42 => Ok(Self::XBcpio),
            0x43 => Ok(Self::XBittorrent),
            0x44 => Ok(Self::XCdf),
            0x45 => Ok(Self::XCdlink),
            0x46 => Ok(Self::XChessPgn),
            0x47 => Ok(Self::XCpio),
            0x48 => Ok(Self::XDebianPackage),
            0x49 => Ok(Self::XDirector),
            0x4A => Ok(Self::XDms),
            0x4B => Ok(Self::XDoom),
            0x4C => Ok(Self::XDvi),
            0x4D => Ok(Self::Flac),
            0x4E => Ok(Self::XFont),
            0x4F => Ok(Self::XFreemind),
            0x50 => Ok(Self::XFuturesplash),
            0x51 => Ok(Self::XGnumeric),
            0x52 => Ok(Self::XGoSgf),
            0x53 => Ok(Self::XGraphingCalculator),
            0x54 => Ok(Self::Gtar),
            0x55 => Ok(Self::XHdf),
            0x56 => Ok(Self::XIca),
            0x57 => Ok(Self::XInternetSignup),
            0x58 => Ok(Self::XIphone),
            0x59 => Ok(Self::Iso),
            0x5A => Ok(Self::XJmol),
            0x5B => Ok(Self::XKchart),
            0x5C => Ok(Self::XKillustrator),
            0x5D => Ok(Self::XKoan),
            0x5E => Ok(Self::XKpresenter),
            0x5F => Ok(Self::XKspread),
            0x60 => Ok(Self::XKword),
            0x61 => Ok(Self::XLatex),
            0x62 => Ok(Self::XLha),
            0x63 => Ok(Self::XLzh),
            0x64 => Ok(Self::XLzx),
            0x65 => Ok(Self::XMaker),
            0x66 => Ok(Self::XMif),
            0x67 => Ok(Self::XMsWmd),
            0x68 => Ok(Self::XMsWmz),
            0x69 => Ok(Self::XMsi),
            0x6A => Ok(Self::XNsProxyAutoconfig),
            0x6B => Ok(Self::XNwc),
            0x6C => Ok(Self::XObject),
            0x6D => Ok(Self::XOzApplication),
            0x6E => Ok(Self::XPkcs12),
            0x6F => Ok(Self::XPkcs7Certreqresp),
            0x70 => Ok(Self::XPkcs7Crl),
            0x71 => Ok(Self::XQuicktimeplayer),
            0x72 => Ok(Self::XShar),
            0x73 => Ok(Self::XShockwaveFlash),
            0x74 => Ok(Self::XStuffit),
            0x75 => Ok(Self::XSv4cpio),
            0x76 => Ok(Self::XSv4crc),
            0x77 => Ok(Self::Tar),
            0x78 => Ok(Self::XTexinfo),
            0x79 => Ok(Self::XTroff),
            0x7A => Ok(Self::XTroffMan),
            0x7B => Ok(Self::XUstar),
            0x7C => Ok(Self::XWaisSource),
            0x7D => Ok(Self::XWingz),
            0x7E => Ok(Self::XWebarchive),
            0x7F => Ok(Self::XWebarchiveXml),
            0x80 => Ok(Self::XX509CaCert),
            0x81 => Ok(Self::XX509UserCert),
            0x82 => Ok(Self::XXcf),
            0x83 => Ok(Self::XXfig),
            0x84 => Ok(Self::XhtmlXml),
            0x85 => Ok(Self::ThreeGppAudio),
            0x86 => Ok(Self::Amr),
            0x87 => Ok(Self::AudioBasic),
            0x88 => Ok(Self::AudioMidi),
            0x89 => Ok(Self::AudioMobileXmf),
            0x8A => Ok(Self::Mp3),
            0x8B => Ok(Self::M3u),
            0x8C => Ok(Self::AudioPrsSid),
            0x8D => Ok(Self::AudioXAiff),
            0x8E => Ok(Self::AudioXGsm),
            0x8F => Ok(Self::AudioXMpegurl),
            0x90 => Ok(Self::Wma),
            0x91 => Ok(Self::AudioXMsWax),
            0x92 => Ok(Self::AudioXPnRealaudio),
            0x93 => Ok(Self::AudioXRealaudio),
            0x94 => Ok(Self::AudioXScpls),
            0x95 => Ok(Self::AudioXSd2),
            0x96 => Ok(Self::Wav),
            0x97 => Ok(Self::Bmp),
            0x98 => Ok(Self::Gif),
            0x99 => Ok(Self::Ico),
            0x9A => Ok(Self::Ief),
            0x9B => Ok(Self::Jpeg),
            0x9C => Ok(Self::Pcx),
            0x9D => Ok(Self::Png),
            0x9E => Ok(Self::Svg),
            0x9F => Ok(Self::Tiff),
            0xA0 => Ok(Self::ImageVndDjvu),
            0xA1 => Ok(Self::ImageVndWapWbmp),
            0xA2 => Ok(Self::ImageXCmuRaster),
            0xA3 => Ok(Self::ImageXCoreldraw),
            0xA4 => Ok(Self::ImageXCoreldrawpattern),
            0xA5 => Ok(Self::ImageXCoreldrawtemplate),
            0xA6 => Ok(Self::ImageXCorelphotopaint),
            0xA7 => Ok(Self::ImageXIcon),
            0xA8 => Ok(Self::ImageXJg),
            0xA9 => Ok(Self::ImageXJng),
            0xAA => Ok(Self::ImageXMsBmp),
            0xAB => Ok(Self::Psd),
            0xAC => Ok(Self::ImageXPortableAnymap),
            0xAD => Ok(Self::ImageXPortableBitmap),
            0xAE => Ok(Self::ImageXPortableGraymap),
            0xAF => Ok(Self::ImageXPortablePixmap),
            0xB0 => Ok(Self::ImageXRgb),
            0xB1 => Ok(Self::ImageXXbitmap),
            0xB2 => Ok(Self::ImageXXpixmap),
            0xB3 => Ok(Self::ImageXXwindowdump),
            0xB4 => Ok(Self::ModelIges),
            0xB5 => Ok(Self::ModelMesh),
            0xB6 => Ok(Self::Calendar),
            0xB7 => Ok(Self::Csv),
            0xB8 => Ok(Self::Css),
            0xB9 => Ok(Self::HtmlFile),
            0xBA => Ok(Self::TextH323),
            0xBB => Ok(Self::TextIuls),
            0xBC => Ok(Self::TextMathml),
            0xBD => Ok(Self::PlainTextFile),
            0xBE => Ok(Self::TextRichtext),
            0xBF => Ok(Self::Rtf),
            0xC0 => Ok(Self::TextTexmacs),
            0xC1 => Ok(Self::TextText),
            0xC2 => Ok(Self::Tsv),
            0xC3 => Ok(Self::Xml),
            0xC4 => Ok(Self::TextXBibtex),
            0xC5 => Ok(Self::TextXBoo),
            0xC6 => Ok(Self::TextXCHdr),
            0xC7 => Ok(Self::TextXCSrc),
            0xC8 => Ok(Self::TextXChdr),
            0xC9 => Ok(Self::TextXComponent),
            0xCA => Ok(Self::TextXCsh),
            0xCB => Ok(Self::TextXCsrc),
            0xCC => Ok(Self::TextXDsrc),
            0xCD => Ok(Self::TextXHaskell),
            0xCE => Ok(Self::TextXJava),
            0xCF => Ok(Self::TextXLiterateHaskell),
            0xD0 => Ok(Self::TextXMoc),
            0xD1 => Ok(Self::TextXPascal),
            0xD2 => Ok(Self::TextXPcsGcd),
            0xD3 => Ok(Self::TextXSetext),
            0xD4 => Ok(Self::TextXTcl),
            0xD5 => Ok(Self::TextXTex),
            0xD6 => Ok(Self::TextXVcalendar),
            0xD7 => Ok(Self::Vcard),
            0xD8 => Ok(Self::Video3Gpp),
            0xD9 => Ok(Self::VideoDl),
            0xDA => Ok(Self::VideoDv),
            0xDB => Ok(Self::VideoFli),
            0xDC => Ok(Self::VideoM4v),
            0xDD => Ok(Self::VideoMpeg),
            0xDE => Ok(Self::VideoMp4),
            0xDF => Ok(Self::VideoQuicktime),
            0xE0 => Ok(Self::VideoVndMpegUrl),
            0xE1 => Ok(Self::VideoXLaAsf),
            0xE2 => Ok(Self::VideoXMng),
            0xE3 => Ok(Self::VideoXMsAsf),
            0xE4 => Ok(Self::VideoXMsWm),
            0xE5 => Ok(Self::VideoXMsWmv),
            0xE6 => Ok(Self::VideoXMsWmx),
            0xE7 => Ok(Self::VideoXMsWvx),
            0xE8 => Ok(Self::VideoXMsVideo),
            0xE9 => Ok(Self::VideoXSgiMovie),
            0xEA => Ok(Self::XConferenceXCooltalk),
            0xEB => Ok(Self::XEpocXSisxApp),
            0xEC => Ok(Self::Text),
            0xED => Ok(Self::Html),
            0xEE => Ok(Self::Bitmap),
            0xEF => Ok(Self::TextAndHtml),
            0xF0 => Ok(Self::Image),
            0xF1 => Ok(Self::Heic),
            0xF2 => Ok(Self::Heif),
            _ => bail!("unknown Xiaomi universalClipboard MIME code 0x{value:02X}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaseMessage {
    pub sequence_id: u8,
    pub is_need_advance_channel: bool,
    pub mime_codes: Vec<MimeCode>,
}

impl BaseMessage {
    pub fn parse(data: &[u8]) -> anyhow::Result<Self> {
        if data.len() < 2 {
            bail!("universalClipboard baseData must contain a header and at least one MIME code");
        }
        if data.len() > MAX_BASE_ITEMS + 1 {
            bail!(
                "universalClipboard baseData advertises {} items; maximum is {MAX_BASE_ITEMS}",
                data.len() - 1
            );
        }

        let header = data[0];
        let mime_codes = data[1..]
            .iter()
            .copied()
            .map(MimeCode::try_from)
            .collect::<anyhow::Result<Vec<_>>>()?;

        Ok(Self {
            sequence_id: header >> 1,
            is_need_advance_channel: (header & 1) != 0,
            mime_codes,
        })
    }

    pub fn to_bytes(&self) -> anyhow::Result<Vec<u8>> {
        if self.sequence_id > MAX_SEQUENCE_ID {
            bail!("sequence_id {} exceeds {MAX_SEQUENCE_ID}", self.sequence_id);
        }
        if self.mime_codes.is_empty() {
            bail!("at least one MIME code is required");
        }
        if self.mime_codes.len() > MAX_BASE_ITEMS {
            bail!(
                "{} MIME codes exceed Xiaomi's {MAX_BASE_ITEMS}-item baseData limit",
                self.mime_codes.len()
            );
        }

        let mut bytes = Vec::with_capacity(self.mime_codes.len() + 1);
        bytes.push((self.sequence_id << 1) | u8::from(self.is_need_advance_channel));
        bytes.extend(self.mime_codes.iter().map(|code| *code as u8));
        Ok(bytes)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexedText {
    pub index: u32,
    pub content: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExtendMessage {
    Empty,
    /// UTF-8 for a single text/HTML item, or the advertised name of one file.
    Single(Vec<u8>),
    /// Textual previews for multi-item clipboard data.
    Multi(Vec<IndexedText>),
}

impl ExtendMessage {
    pub fn parse(data: &[u8], mime_codes: &[MimeCode]) -> anyhow::Result<Self> {
        if data.is_empty() {
            return Ok(Self::Empty);
        }
        if mime_codes.is_empty() {
            bail!("extendData cannot be parsed without MIME metadata");
        }

        if mime_codes.len() == 1 {
            // Android intentionally emits no direct payload for the combined
            // text+HTML type. Its content is obtained over the advanced path.
            if mime_codes[0] == MimeCode::TextAndHtml {
                bail!("combined text+HTML must not contain direct extendData");
            }
            if matches!(mime_codes[0], MimeCode::Text | MimeCode::Html) {
                if data.len() > ADVANCED_TEXT_THRESHOLD_BYTES {
                    bail!(
                        "single-item text extendData is {} bytes; publisher limit is {ADVANCED_TEXT_THRESHOLD_BYTES}",
                        data.len()
                    );
                }
                std::str::from_utf8(data).context("single-item extendData is not UTF-8")?;
            }
            return Ok(Self::Single(data.to_vec()));
        }

        if data.len() > MAX_MULTI_EXTEND_BYTES {
            bail!(
                "multi-item extendData is {} bytes; publisher limit is {MAX_MULTI_EXTEND_BYTES}",
                data.len()
            );
        }

        let mut offset = 0usize;
        let mut items = Vec::new();
        let mut indexes = HashSet::new();
        while offset < data.len() {
            if data.len() - offset < 8 {
                bail!("truncated multi-item extendData header at offset {offset}");
            }

            let index = u32::from_le_bytes(data[offset..offset + 4].try_into().unwrap());
            let length =
                u32::from_le_bytes(data[offset + 4..offset + 8].try_into().unwrap()) as usize;
            offset += 8;

            let end = offset
                .checked_add(length)
                .context("multi-item extendData length overflow")?;
            if end > data.len() {
                bail!(
                    "multi-item extendData item {index} declares {length} bytes but only {} remain",
                    data.len() - offset
                );
            }
            if index as usize >= mime_codes.len() {
                break;
            }
            if !indexes.insert(index) {
                bail!("duplicate multi-item extendData index {index}");
            }
            let content = std::str::from_utf8(&data[offset..end])
                .with_context(|| format!("multi-item extendData item {index} is not UTF-8"))?
                .to_owned();
            items.push(IndexedText { index, content });
            offset = end;
        }

        Ok(Self::Multi(items))
    }

    pub fn to_bytes(&self) -> anyhow::Result<Vec<u8>> {
        match self {
            Self::Empty => Ok(Vec::new()),
            Self::Single(bytes) => Ok(bytes.clone()),
            Self::Multi(items) => {
                let mut bytes = Vec::new();
                let mut indexes = HashSet::new();
                for item in items {
                    if !indexes.insert(item.index) {
                        bail!("duplicate multi-item extendData index {}", item.index);
                    }
                    let content = item.content.as_bytes();
                    let length = u32::try_from(content.len())
                        .context("multi-item text is too large to encode")?;
                    let next_len = bytes
                        .len()
                        .checked_add(8)
                        .and_then(|n| n.checked_add(content.len()))
                        .context("multi-item extendData length overflow")?;
                    if next_len > MAX_MULTI_EXTEND_BYTES {
                        // This matches `UniversalClipData.toExtendMessage`: the
                        // item that would cross 2048 bytes, and all following
                        // items, are omitted.
                        break;
                    }
                    bytes.extend_from_slice(&item.index.to_le_bytes());
                    bytes.extend_from_slice(&length.to_le_bytes());
                    bytes.extend_from_slice(content);
                }
                Ok(bytes)
            }
        }
    }

    pub fn utf8_text(&self) -> Option<&str> {
        match self {
            Self::Single(bytes) => std::str::from_utf8(bytes).ok(),
            Self::Multi(items) => items.first().map(|item| item.content.as_str()),
            Self::Empty => None,
        }
    }
}

/// The two arrays carried by Xiaomi's Java `MessageData` object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageDataPayload {
    pub base_data: Vec<u8>,
    pub extend_data: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TopicMessage {
    pub base: BaseMessage,
    pub extend: ExtendMessage,
}

/// Metadata published on MessageCenter before the actual file is fetched over
/// Xiaomi's authenticated `universalClipboard` business channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileAdvertisement {
    pub sequence_id: u8,
    pub mime_code: MimeCode,
    pub file_name: String,
}

impl TopicMessage {
    pub fn from_message_data(payload: &MessageDataPayload) -> anyhow::Result<Self> {
        let base = BaseMessage::parse(&payload.base_data)?;
        let extend = ExtendMessage::parse(&payload.extend_data, &base.mime_codes)?;
        Ok(Self { base, extend })
    }

    pub fn to_message_data(&self) -> anyhow::Result<MessageDataPayload> {
        let base_data = self.base.to_bytes()?;
        let extend_data = self.extend.to_bytes()?;

        if self.base.mime_codes.len() > 1 {
            if let ExtendMessage::Multi(items) = &self.extend {
                for item in items {
                    if item.index as usize >= self.base.mime_codes.len() {
                        bail!(
                            "multi-item extendData index {} is outside {} MIME entries",
                            item.index,
                            self.base.mime_codes.len()
                        );
                    }
                }
            } else if !matches!(self.extend, ExtendMessage::Empty) {
                bail!("multiple MIME entries require multi-item extendData");
            }
        }

        Ok(MessageDataPayload {
            base_data,
            extend_data,
        })
    }

    pub fn new_text(sequence_id: u8, text: &str) -> Self {
        let is_long = text.len() > INLINE_TEXT_LIMIT_BYTES;
        Self {
            base: BaseMessage {
                sequence_id,
                is_need_advance_channel: is_long,
                mime_codes: vec![MimeCode::Text],
            },
            extend: if is_long {
                ExtendMessage::Empty
            } else {
                ExtendMessage::Single(text.as_bytes().to_vec())
            },
        }
    }

    /// Builds the static-topic advertisement used for one file or image. The
    /// file bytes are deliberately not embedded in MessageCenter; HyperOS asks
    /// for them on the authenticated Channel SDK stream only when needed.
    pub fn new_file(sequence_id: u8, file_name: &str, mime_code: MimeCode) -> anyhow::Result<Self> {
        if file_name.is_empty() || file_name.as_bytes().contains(&0) {
            bail!("Xiaomi clipboard file name is empty or contains NUL");
        }
        if matches!(
            mime_code,
            MimeCode::Text | MimeCode::Html | MimeCode::TextAndHtml
        ) {
            bail!("universal clipboard pseudo-MIME cannot advertise a file");
        }
        Ok(Self {
            base: BaseMessage {
                sequence_id,
                // Xiaomi's publisher keeps this bit clear for files. The
                // provider URI fetch itself opens the advanced channel later.
                is_need_advance_channel: false,
                mime_codes: vec![mime_code],
            },
            extend: ExtendMessage::Single(file_name.as_bytes().to_vec()),
        })
    }

    pub fn get_text(&self) -> Option<&str> {
        match (&self.base.mime_codes[..], &self.extend) {
            ([MimeCode::Text] | [MimeCode::Html], ExtendMessage::Single(bytes)) => {
                std::str::from_utf8(bytes).ok()
            }
            (codes, ExtendMessage::Multi(entries)) if codes.len() > 1 => entries
                .iter()
                .find(|entry| {
                    matches!(
                        codes.get(entry.index as usize),
                        Some(MimeCode::Text | MimeCode::Html)
                    )
                })
                .map(|entry| entry.content.as_str()),
            _ => None,
        }
    }

    /// Returns the `(item_index, mime_code)` to request over `RequestTextContent`
    /// when a text or HTML publication omitted inline `extendData` (or used
    /// combined `TextAndHtml`, which is mapped to `MimeCode::Text`).
    pub fn needs_remote_text_fetch_item(&self) -> Option<(usize, MimeCode)> {
        if let Some(idx) = self
            .base
            .mime_codes
            .iter()
            .position(|code| *code == MimeCode::TextAndHtml)
        {
            if self.get_text().is_none() {
                return Some((idx, MimeCode::Text));
            }
        }
        if self.get_text().is_none() {
            if let Some((idx, code)) = self
                .base
                .mime_codes
                .iter()
                .copied()
                .enumerate()
                .find(|(_, code)| matches!(code, MimeCode::Text | MimeCode::Html))
            {
                return Some((idx, code));
            }
        }
        None
    }

    /// Returns the MIME code to request over `RequestTextContent` when a text
    /// or HTML publication omitted inline `extendData` (or used combined
    /// `TextAndHtml`).
    pub fn needs_remote_text_fetch(&self) -> Option<MimeCode> {
        self.needs_remote_text_fetch_item().map(|(_, code)| code)
    }

    /// Returns the first file/image advertised by this topic message.
    ///
    /// Supports both single-item and multi-item file/image announcements and
    /// allows `ExtendMessage::Empty` (falling back to a generated filename
    /// until `RequestFileInfo` resolves the real name).
    pub fn get_file(&self) -> Option<FileAdvertisement> {
        let mime_code = self
            .base
            .mime_codes
            .iter()
            .copied()
            .find(|code| {
                !matches!(
                    code,
                    MimeCode::Text | MimeCode::Html | MimeCode::TextAndHtml
                )
            })?;
        let file_name = match &self.extend {
            ExtendMessage::Single(file_name) => {
                let file_name = std::str::from_utf8(file_name).ok()?.trim();
                if file_name.is_empty()
                    || file_name.len() > 1024
                    || file_name.as_bytes().contains(&0)
                {
                    return None;
                }
                file_name.to_owned()
            }
            ExtendMessage::Empty => format!(
                "clipboard-item-{}.{}",
                self.base.sequence_id,
                mime_code.default_extension()
            ),
            ExtendMessage::Multi(_) => return None,
        };
        Some(FileAdvertisement {
            sequence_id: self.base.sequence_id,
            mime_code,
            file_name,
        })
    }

    /// Extracts all file/image advertisements declared in this message.
    ///
    /// For multi-file clips (up to 7 MIME codes in baseData), each file item is assigned
    /// its MIME code and an index-based default name if not in extendData.
    pub fn get_all_files(&self) -> Vec<FileAdvertisement> {
        let mut results = Vec::new();
        let file_mimes: Vec<(usize, MimeCode)> = self
            .base
            .mime_codes
            .iter()
            .copied()
            .enumerate()
            .filter(|(_, code)| {
                !matches!(
                    code,
                    MimeCode::Text | MimeCode::Html | MimeCode::TextAndHtml
                )
            })
            .collect();

        if file_mimes.is_empty() {
            return results;
        }

        if file_mimes.len() == 1 {
            if let Some(file) = self.get_file() {
                return vec![file];
            }
        }

        for (idx, mime_code) in file_mimes {
            let file_name = match &self.extend {
                ExtendMessage::Single(bytes) if idx == 0 => {
                    std::str::from_utf8(bytes).ok().map(|s| s.trim().to_string()).unwrap_or_else(|| {
                        format!("clipboard-item-{}-{}.{}", self.base.sequence_id, idx, mime_code.default_extension())
                    })
                }
                ExtendMessage::Multi(items) => {
                    items.iter().find(|it| it.index == idx as u32).map(|it| it.content.clone()).unwrap_or_else(|| {
                        format!("clipboard-item-{}-{}.{}", self.base.sequence_id, idx, mime_code.default_extension())
                    })
                }
                _ => format!("clipboard-item-{}-{}.{}", self.base.sequence_id, idx, mime_code.default_extension()),
            };
            results.push(FileAdvertisement {
                sequence_id: self.base.sequence_id,
                mime_code,
                file_name,
            });
        }
        results
    }

    /// Creates a topic message that advertises up to 7 file/image items.
    pub fn new_files(sequence_id: u8, items: &[(String, MimeCode)]) -> anyhow::Result<Self> {
        if items.is_empty() {
            bail!("Xiaomi clipboard file advertisement must declare at least one item");
        }
        let mime_codes: Vec<MimeCode> = items.iter().map(|(_, code)| *code).collect();
        let extend = if items.len() == 1 {
            let file_name = &items[0].0;
            if file_name.is_empty() || file_name.as_bytes().contains(&0) {
                bail!("Xiaomi clipboard file name is empty or contains NUL");
            }
            ExtendMessage::Single(file_name.as_bytes().to_vec())
        } else {
            ExtendMessage::Empty
        };
        Ok(Self {
            base: BaseMessage {
                sequence_id,
                is_need_advance_channel: false,
                mime_codes,
            },
            extend,
        })
    }

    /// Whether this topic message requests an advanced/dedicated channel.
    pub fn is_need_advance_channel(&self) -> bool {
        self.base.is_need_advance_channel
    }

    /// Whether any MIME entry in this message is text/plain, html, or text+html.
    pub fn is_text_item(&self) -> bool {
        self.base
            .mime_codes
            .iter()
            .any(|c| matches!(c, MimeCode::Text | MimeCode::Html | MimeCode::TextAndHtml))
    }

    /// Alias for `is_text_item`.
    pub fn has_text_mime(&self) -> bool {
        self.is_text_item()
    }

    /// Whether this topic message represents text that requires a GATT or KCP
    /// thumbnail fetch to obtain its complete content.
    pub fn requires_thumbnail_fetch(&self) -> bool {
        self.is_text_item()
            && (self.base.is_need_advance_channel || matches!(self.extend, ExtendMessage::Empty))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apk_mime_indexes_are_exact() {
        assert_eq!(MIME_TABLE.len(), 243);
        for index in 0u8..=0xF2 {
            let code = MimeCode::try_from(index).unwrap();
            assert_eq!(code as u8, index);
            assert_eq!(code.as_mime_str(), MIME_TABLE[index as usize]);
            assert_eq!(code.to_mime_str(), MIME_TABLE[index as usize]);
            assert_eq!(MimeCode::from_mime_str(code.as_mime_str()), Some(code));
        }
        assert!(MimeCode::try_from(0xF3).is_err());

        assert_eq!(MimeCode::OctetStream as u8, 0x00);
        assert_eq!(MimeCode::Ogg as u8, 0x0A);
        assert_eq!(MimeCode::Pdf as u8, 0x0B);
        assert_eq!(MimeCode::Rar as u8, 0x0F);
        assert_eq!(MimeCode::Zip as u8, 0x12);
        assert_eq!(MimeCode::Apk as u8, 0x13);
        assert_eq!(MimeCode::MsWord as u8, 0x23);
        assert_eq!(MimeCode::Docx as u8, 0x24);
        assert_eq!(MimeCode::MsExcel as u8, 0x26);
        assert_eq!(MimeCode::Xlsx as u8, 0x27);
        assert_eq!(MimeCode::MsPowerPoint as u8, 0x29);
        assert_eq!(MimeCode::Pptx as u8, 0x2A);
        assert_eq!(MimeCode::Flac as u8, 0x4D);
        assert_eq!(MimeCode::Gtar as u8, 0x54);
        assert_eq!(MimeCode::Iso as u8, 0x59);
        assert_eq!(MimeCode::Tar as u8, 0x77);
        assert_eq!(MimeCode::ThreeGppAudio as u8, 0x85);
        assert_eq!(MimeCode::Amr as u8, 0x86);
        assert_eq!(MimeCode::Mp3 as u8, 0x8A);
        assert_eq!(MimeCode::M3u as u8, 0x8B);
        assert_eq!(MimeCode::Wma as u8, 0x90);
        assert_eq!(MimeCode::Wav as u8, 0x96);
        assert_eq!(MimeCode::Jpeg as u8, 0x9B);
        assert_eq!(MimeCode::Png as u8, 0x9D);
        assert_eq!(MimeCode::Psd as u8, 0xAB);
        assert_eq!(MimeCode::Calendar as u8, 0xB6);
        assert_eq!(MimeCode::Csv as u8, 0xB7);
        assert_eq!(MimeCode::Css as u8, 0xB8);
        assert_eq!(MimeCode::HtmlFile as u8, 0xB9);
        assert_eq!(MimeCode::PlainTextFile as u8, 0xBD);
        assert_eq!(MimeCode::Rtf as u8, 0xBF);
        assert_eq!(MimeCode::Tsv as u8, 0xC2);
        assert_eq!(MimeCode::Xml as u8, 0xC3);
        assert_eq!(MimeCode::Vcard as u8, 0xD7);
        assert_eq!(MimeCode::Text as u8, 0xEC);
        assert_eq!(MimeCode::Html as u8, 0xED);
        assert_eq!(MimeCode::Bitmap as u8, 0xEE);
        assert_eq!(MimeCode::TextAndHtml as u8, 0xEF);
        assert_eq!(MimeCode::Image as u8, 0xF0);
        assert_eq!(MimeCode::Heic as u8, 0xF1);
        assert_eq!(MimeCode::Heif as u8, 0xF2);

        assert_eq!(
            MimeCode::from_mime_str("text/plain"),
            Some(MimeCode::PlainTextFile)
        );
        assert_eq!(
            MimeCode::from_mime_str("text/html"),
            Some(MimeCode::HtmlFile)
        );
        assert_eq!(
            MimeCode::from_mime_str("text/universal"),
            Some(MimeCode::Text)
        );
        assert_eq!(
            MimeCode::from_mime_str("text/universal-html"),
            Some(MimeCode::Html)
        );
        assert_eq!(MimeCode::from_mime_str("image/png"), Some(MimeCode::Png));
        assert_eq!(MimeCode::from_mime_str("audio/mp3"), Some(MimeCode::Mp3));
        assert_eq!(MimeCode::from_mime_str("audio/wav"), Some(MimeCode::Wav));
        assert_eq!(
            MimeCode::from_mime_str("application/x-rar-compressed"),
            Some(MimeCode::Rar)
        );
        assert_eq!(MimeCode::from_mime_str("text/csv"), Some(MimeCode::Csv));
        assert_eq!(
            MimeCode::from_mime_str("application/xml"),
            Some(MimeCode::Xml)
        );
        assert_eq!(
            MimeCode::from_mime_str("image/vnd.microsoft.icon"),
            Some(MimeCode::Ico)
        );
        assert_eq!(
            MimeCode::from_file_mime_or_default("text/universal"),
            MimeCode::OctetStream
        );
        assert_eq!(
            MimeCode::from_file_mime_or_default("application/unknown"),
            MimeCode::OctetStream
        );
        assert_eq!(
            MimeCode::from_file_mime_or_default("text/plain"),
            MimeCode::PlainTextFile
        );
    }

    #[test]
    fn video_mime_indexes_match_apk_mime_map() {
        // Verified against MimeUtils.mMimeMap in com.milink.service:
        // the enum values are insertion indexes into the LinkedHashMap.
        assert_eq!(MimeCode::Video3Gpp as u8, 0xD8);
        assert_eq!(MimeCode::VideoM4v as u8, 0xDC);
        assert_eq!(MimeCode::VideoMpeg as u8, 0xDD);
        assert_eq!(MimeCode::VideoMp4 as u8, 0xDE);
        assert_eq!(MimeCode::VideoQuicktime as u8, 0xDF);
        assert_eq!(MimeCode::VideoXMsWmv as u8, 0xE5);
        assert_eq!(MimeCode::VideoXMsVideo as u8, 0xE8);
        assert_eq!(
            MimeCode::from_mime_str("video/mp4"),
            Some(MimeCode::VideoMp4)
        );
        assert_eq!(MimeCode::VideoMp4.to_mime_str(), "video/mp4");
        assert_eq!(MimeCode::try_from(0xDE).unwrap(), MimeCode::VideoMp4);
        assert_eq!(MimeCode::from_mime_str("video/webm"), None);
        assert_eq!(MimeCode::Ief as u8, 0x9A);
        assert_eq!(MimeCode::Pcx as u8, 0x9C);
    }

    #[test]
    fn base_message_matches_apk_layout() {
        let message = BaseMessage {
            sequence_id: 5,
            is_need_advance_channel: true,
            mime_codes: vec![MimeCode::Text],
        };
        let bytes = message.to_bytes().unwrap();
        assert_eq!(bytes, [0x0B, 0xEC]);
        assert_eq!(BaseMessage::parse(&bytes).unwrap(), message);
    }

    #[test]
    fn base_message_rejects_unknown_or_too_many_mimes() {
        assert_eq!(
            BaseMessage::parse(&[0, 0]).unwrap().mime_codes,
            vec![MimeCode::OctetStream]
        );
        assert!(BaseMessage::parse(&[0, 0xF3]).is_err());
        assert!(BaseMessage::parse(&[0, 0xEC, 0xED, 0xEE, 0xEF, 0xEC, 0xED, 0xEE, 0xEF]).is_err());
    }

    #[test]
    fn file_message_advertises_name_without_advanced_bit() {
        let message = TopicMessage::new_file(7, "photo.png", MimeCode::Png).unwrap();
        let payload = message.to_message_data().unwrap();
        assert_eq!(payload.base_data, [14, 0x9D]);
        assert_eq!(payload.extend_data, b"photo.png");
        assert_eq!(TopicMessage::from_message_data(&payload).unwrap(), message);
        assert_eq!(
            message.get_file(),
            Some(FileAdvertisement {
                sequence_id: 7,
                mime_code: MimeCode::Png,
                file_name: "photo.png".to_owned(),
            })
        );

        let multi_empty = TopicMessage {
            base: BaseMessage {
                sequence_id: 8,
                is_need_advance_channel: false,
                mime_codes: vec![MimeCode::Png, MimeCode::Jpeg],
            },
            extend: ExtendMessage::Empty,
        };
        assert_eq!(
            multi_empty.get_file(),
            Some(FileAdvertisement {
                sequence_id: 8,
                mime_code: MimeCode::Png,
                file_name: "clipboard-item-8.png".to_owned(),
            })
        );
    }

    #[test]
    fn text_and_invalid_file_names_are_not_file_advertisements() {
        assert!(TopicMessage::new_text(1, "hello").get_file().is_none());
        let message = TopicMessage {
            base: BaseMessage {
                sequence_id: 2,
                is_need_advance_channel: false,
                mime_codes: vec![MimeCode::Png],
            },
            extend: ExtendMessage::Single(vec![0xff]),
        };
        assert!(message.get_file().is_none());
    }

    #[test]
    fn text_message_round_trips_as_separate_arrays() {
        let message = TopicMessage::new_text(1, "Hello 你好");
        let payload = message.to_message_data().unwrap();
        assert_eq!(payload.base_data, [0x02, 0xEC]);
        assert_eq!(payload.extend_data, "Hello 你好".as_bytes());

        let parsed = TopicMessage::from_message_data(&payload).unwrap();
        assert_eq!(parsed.get_text(), Some("Hello 你好"));
        assert_eq!(parsed.needs_remote_text_fetch(), None);
        assert_eq!(parsed.base.sequence_id, 1);
    }

    #[test]
    fn long_utf8_text_requests_advanced_channel_without_inline_extend() {
        let exact = "a".repeat(INLINE_TEXT_LIMIT_BYTES);
        let exact_msg = TopicMessage::new_text(1, &exact);
        assert!(!exact_msg.base.is_need_advance_channel);
        assert_eq!(exact_msg.get_text(), Some(exact.as_str()));
        assert_eq!(exact_msg.needs_remote_text_fetch(), None);

        let over = format!("{}界", "a".repeat(INLINE_TEXT_LIMIT_BYTES - 1));
        assert!(over.len() > INLINE_TEXT_LIMIT_BYTES);
        let over_msg = TopicMessage::new_text(2, &over);
        assert!(over_msg.base.is_need_advance_channel);
        assert_eq!(over_msg.extend, ExtendMessage::Empty);
        assert_eq!(over_msg.get_text(), None);
        assert_eq!(over_msg.needs_remote_text_fetch(), Some(MimeCode::Text));
    }

    #[test]
    fn multi_item_extend_is_strict_little_endian_tlv() {
        let extend = ExtendMessage::Multi(vec![
            IndexedText {
                index: 0,
                content: "first".into(),
            },
            IndexedText {
                index: 1,
                content: "第二".into(),
            },
        ]);
        let bytes = extend.to_bytes().unwrap();
        let parsed = ExtendMessage::parse(&bytes, &[MimeCode::Text, MimeCode::Html]).unwrap();
        assert_eq!(parsed, extend);

        let mut truncated = bytes;
        truncated.pop();
        assert!(ExtendMessage::parse(&truncated, &[MimeCode::Text, MimeCode::Html]).is_err());
    }

    #[test]
    fn multi_item_publisher_stops_before_2048_bytes() {
        let extend = ExtendMessage::Multi(vec![
            IndexedText {
                index: 0,
                content: "a".repeat(2000),
            },
            IndexedText {
                index: 1,
                content: "b".repeat(100),
            },
        ]);
        let bytes = extend.to_bytes().unwrap();
        assert_eq!(bytes.len(), 2008);
        let parsed = ExtendMessage::parse(&bytes, &[MimeCode::Text, MimeCode::Text]).unwrap();
        assert_eq!(
            parsed,
            ExtendMessage::Multi(vec![IndexedText {
                index: 0,
                content: "a".repeat(2000),
            }])
        );
    }

    #[test]
    fn multi_item_extend_ignores_out_of_bounds_index_and_text_and_html_fetches_remote() {
        let mut bytes = Vec::new();
        // Item 0: TextAndHtml (inline HTML should not be treated as direct text)
        bytes.extend_from_slice(&0u32.to_le_bytes());
        bytes.extend_from_slice(&11u32.to_le_bytes());
        bytes.extend_from_slice(b"<b>rich</b>");
        // Item 5: out of bounds for 2-item mime_codes -> stops parsing without error
        bytes.extend_from_slice(&5u32.to_le_bytes());
        bytes.extend_from_slice(&5u32.to_le_bytes());
        bytes.extend_from_slice(b"extra");

        let parsed =
            ExtendMessage::parse(&bytes, &[MimeCode::TextAndHtml, MimeCode::Png]).unwrap();
        assert_eq!(
            parsed,
            ExtendMessage::Multi(vec![IndexedText {
                index: 0,
                content: "<b>rich</b>".into(),
            }])
        );

        let msg = TopicMessage {
            base: BaseMessage {
                sequence_id: 9,
                is_need_advance_channel: false,
                mime_codes: vec![MimeCode::Png, MimeCode::TextAndHtml],
            },
            extend: ExtendMessage::Multi(vec![IndexedText {
                index: 1,
                content: "<b>rich</b>".into(),
            }]),
        };
        assert_eq!(msg.get_text(), None);
        assert_eq!(msg.needs_remote_text_fetch_item(), Some((1, MimeCode::Text)));
        assert_eq!(msg.needs_remote_text_fetch(), Some(MimeCode::Text));

        let files = TopicMessage::new_files(
            3,
            &[
                ("a.png".to_owned(), MimeCode::Png),
                ("b.jpg".to_owned(), MimeCode::Jpeg),
            ],
        )
        .unwrap();
        assert!(!files.base.is_need_advance_channel);
    }

    #[test]
    fn rx_accepts_single_text_up_to_20480_bytes() {
        let payload = MessageDataPayload {
            base_data: vec![0x02, MimeCode::Text as u8],
            extend_data: vec![b'x'; ADVANCED_TEXT_THRESHOLD_BYTES],
        };
        let parsed = TopicMessage::from_message_data(&payload).unwrap();
        assert_eq!(parsed.get_text().unwrap().len(), ADVANCED_TEXT_THRESHOLD_BYTES);
    }
}
