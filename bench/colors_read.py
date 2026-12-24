import subprocess
r=subprocess.run(["ffmpeg","-v","error","-i","last.png","-f","rawvideo","-pix_fmt","rgb24","-"],capture_output=True).stdout
y=open("last.yuv","rb").read()[-1920*1080*3//2:]
C=["000000","202020","404040","606060","808080","c0c0c0","ffffff","ff0000","00ff00","0000ff","3e5a6d","607b8c"]
for i,c in enumerate(C):
    x=i*160+80; o=(540*1920+x)*3; Y=y[540*1920+x]; U=y[1920*1080+270*960+x//2]; V=y[1920*1080*5//4+270*960+x//2]
    R,G,B=[int(c[k:k+2],16) for k in (0,2,4)]; ey=16+219/255*(.2126*R+.7152*G+.0722*B)
    print(c,(R,G,B),"->",tuple(r[o:o+3]),"Y",Y,"want %.0f"%ey,"UV",U,V)
