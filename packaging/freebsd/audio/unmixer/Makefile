PORTNAME=	unmixer
DISTVERSION=	0.1.0
CATEGORIES=	audio

MAINTAINER=	59060719+phijazz@users.noreply.github.com
COMMENT=	Audio mixer in the spirit of jack_mixer, for JACK and PipeWire
WWW=		https://github.com/phijazz/unmixer

LICENSE=	BSD2CLAUSE
LICENSE_FILE=	${WRKSRC}/LICENSE

# Both are opened at run time (JACK client library, keyboard handling of the window).
LIB_DEPENDS=	libjack.so:audio/jack \
		libxkbcommon.so:x11/libxkbcommon

USES=		cargo
USE_GITHUB=	yes
GH_ACCOUNT=	phijazz
GH_TAGNAME=	35a5e4bdcbcbbe129adcbe985c0337b874ce60a4

PLIST_FILES=	bin/unmixer \
		share/applications/unmixer.desktop \
		share/icons/hicolor/scalable/apps/unmixer.svg

post-install:
	${STRIP_CMD} ${STAGEDIR}${PREFIX}/bin/unmixer
	${MKDIR} ${STAGEDIR}${PREFIX}/share/applications \
		${STAGEDIR}${PREFIX}/share/icons/hicolor/scalable/apps
	${INSTALL_DATA} ${WRKSRC}/packaging/unmixer.desktop \
		${STAGEDIR}${PREFIX}/share/applications/unmixer.desktop
	${INSTALL_DATA} ${WRKSRC}/assets/icon.svg \
		${STAGEDIR}${PREFIX}/share/icons/hicolor/scalable/apps/unmixer.svg

.include <bsd.port.mk>
