import AppKit
// usage: render in.svg out.png width [height]
let a=CommandLine.arguments, w=Int(a[3])!, h=a.count>4 ? Int(a[4])! : w
guard let img=NSImage(contentsOfFile:a[1]) else { fatalError("svg") }
// Pin sRGB so the output does not depend on the build machine's display.
let rep=NSBitmapImageRep(bitmapDataPlanes:nil,pixelsWide:w,pixelsHigh:h,bitsPerSample:8,samplesPerPixel:4,hasAlpha:true,isPlanar:false,colorSpaceName:.calibratedRGB,bytesPerRow:0,bitsPerPixel:0)!.retagging(with:.sRGB)!
rep.size=NSSize(width:w,height:h)
NSGraphicsContext.saveGraphicsState()
let c=NSGraphicsContext(bitmapImageRep:rep)!; c.imageInterpolation = .high; NSGraphicsContext.current=c
img.draw(in:NSRect(x:0,y:0,width:w,height:h),from:.zero,operation:.copy,fraction:1)
NSGraphicsContext.restoreGraphicsState()
try! rep.representation(using:.png,properties:[:])!.write(to:URL(fileURLWithPath:a[2]))
